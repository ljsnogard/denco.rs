//! 泛型 over `abs_buff` trait 的 sans-io 异步驱动（feature = `driver-buffex`）。
//!
//! 本模块**不接触任何具体运行时**：只依赖
//! [`TrBuffRead`] / [`TrBuffWrite`]（`abs_buff`）与
//! [`TrCancellationToken`]（`abs_cancel`），因此 buffex 环、
//! [`abs_buff::SliceBuffRead`] / [`abs_buff::SliceBuffWrite`] 内存设备、以及外部 crate
//! 提供的任意 `TrBuffRead`/`TrBuffWrite` 设备都能复用同一份驱动代码（本 crate 自己
//! 不再依赖 tokio/compio 的 buffex 适配器）。
//! `driver-buffex` **不隐含 `std`**：驱动本身是 `no_std`（`core` + `abs_buff`），
//! 只有测试与 `driver-tokio`/`driver-compio` 的独立实现才需要 `std`。
//!
//! # 提供的能力
//!
//! * [`decode`]：从任意 `TrBuffRead` 设备读取并解码一条完整消息；
//! * [`encode`]：把任意 `TrEncoder` 的输出写进任意 `TrBuffWrite` 设备；
//! * [`block_on`]：noop-waker 执行器，用于驱动「每次 poll 都立即就绪」的内存设备
//!   （如 `SliceBuffRead` / `SliceBuffWrite`），不需要 async runtime。
//!
//! # 取消（AGENTS #4）
//!
//! [`decode`]/[`encode`] 都接收任意 [`TrCancellationToken`] 作为**入参**，内部每个
//! await 点用 `may_cancel_with(cancel.child_token())` 包裹，循环头再查
//! `cancel.is_cancelled()` 快速失败；令牌触发时返回
//! [`DriverError::Cancelled`](super::DriverError::Cancelled)，不 panic。被取消时
//! decoder/encoder 随 future 一起释放，不能续读/续写（需要重试时重新构造）。
//!
//! # 实现约定
//!
//! 1. **写侧零额外拷贝**：编码时直接把 `TrSegmMut::first_segm_mut()` 借出的设备
//!    可写段（`&mut [MaybeUninit<u8>]`）转成 `&mut [u8]` 交给
//!    `TrEncodeMachine::feed`，再按状态机报告的 `written` 用
//!    `ManualCommitSegmMut::commit_unchecked` 手动提交。**没有**
//!    「machine → 本地窗口 → 再 `move_items_from` 拷进设备段」的中间拷贝；
//!    这一步是 AGENTS #7 允许的 `unsafe`，安全性由本模块内的不变量论证（每处
//!    `// SAFETY:` 注释）保证，不交给调用方；
//! 2. **读侧保持安全**：解码把段视图 `&[u8]` 直接交给 `feed`，并用
//!    `ManualCommitSegmRef::commit`（`u8: Copy` 的安全提交）按 `read_count()`
//!    精确提交，不需要 `unsafe`；
//! 3. **不 spawn、不要求 `Send`**：驱动只借用设备，future 与 runtime 无关；
//! 4. **不自动 flush/close**：泛型驱动不知道设备收尾语义；需要收尾的设备用
//!    `TrBuffFlush` 的 `flush_async`/`close_async`（tokio/compio 便捷层已内置）。
//!
//! # 取消安全与手动提交段
//!
//! 取消发生在两个层次：
//!
//! * **await 期间**：`.may_cancel_with(cancel.child_token())` 让 `write_async` /
//!   `read_async` 的 future 在令牌触发时返回，驱动把错误映射为
//!   [`DriverError::Cancelled`](super::DriverError::Cancelled)；
//! * **手动提交段的生命周期**：段视图按值来自设备借出。正常/取消/错误路径下
//!   段视图要么被 `commit_unchecked(written)` 提交后丢弃，要么未提交直接按值
//!   drop（`ManualCommitSegmMut`/`SegmMut` 的 `drop` 通过 `TrReclaim` 上报提交
//!   量）。因此**不会**出现「提交后再次提交」（`commit_unchecked` 消费 `self`，
//!   类型系统保证只能提交一次）或「提交了未初始化的槽位」（只提交 `feed` /
//!   `written()` 报告的有效前缀）；取消时未提交的槽位仍是未初始化状态，设备不会
//!   把它们当 `u8` 读取。
//!
//! # 取消安全 future 的生成
//!
//! 内部 async fn 用 [`gen_mcf2::gen_may_cancel_future`] 生成「可取消 future」，
//! 生成类型保持**私有**；公开面只有 [`decode`]/[`encode`] 两个返回 `impl Future`
//! 的普通函数，避免公开类型爆炸。
//!
//! # Examples
//!
//! 见 [`decode`] / [`encode`] / [`block_on`] 的 `# Examples`。

use core::{future::Future, ops::DerefMut};

use crate::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    en::{TrEncodeError, TrEncodeMachine, TrEncoder},
};
use abs_buff::{
    Demand, TrBuffRead, TrBuffTryRead, TrBuffTryWrite, TrBuffWrite,
    buffer::{TrSegmMut, TrSegmRef},
    error::{ReadErrTag, TrTaggedError, WriteErrTag},
};
use abs_cancel::{TrCancellationToken, TrMayCancel};
use gen_mcf2::gen_may_cancel_future;

use super::error_::DriverError;

/// `block_on` 的最大轮询次数（与现有测试驱动一致）。
const MAX_POLLS_: usize = 16384usize;

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 读取并解码一条完整消息（取消安全实现，`gen_may_cancel_future` 生成类型）。
#[gen_may_cancel_future(Decode, pub(crate), new(pub(crate)))]
async fn decode_driver_<'a, D, T, R, C>(
    mut decoder: D,
    reader: &'a mut R,
    _outlive: core::marker::PhantomData<(&'a D, &'a T)>,
    cancel: C,
) -> Result<D::Output, DriverError<D::Error, <R as TrBuffTryRead<u8>>::Err>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
{
    let mut machine = decoder.machine();
    // `DecodeMachineStatus::Progress` 不携带累计消费量，EOF 错误的偏移只能由驱动
    // 自己累计（`total`）；`feed` 返回的 `read` 是每一段已提交量。
    let mut total = 0usize;
    let outcome = 'drive: loop {
        // 取消的快速失败路径：适配器自己也会在 park 点响应取消，这里只是提前返回，
        // 避免对一个已经取消的令牌继续借段（AGENTS #4：不得假定调用者不会取消）。
        if cancel.is_cancelled() {
            break Err(DriverError::Cancelled);
        }
        let st = machine.status().map_err(DriverError::Machine)?;
        if st.total_consumed().is_some() {
            break Ok(());
        }
        // `needed == 0` 表示「不确定」，交给缓冲区决定上限。
        let demand = match st.needed_count() {
            Some(needed) if needed > 0 => Demand::no_more_than(needed),
            _ => Demand::no_more_than(usize::MAX),
        };
        let mut x = reader
            .read_async(&demand)
            .may_cancel_with(cancel.child_token())
            .await;
        let mut fed = 0usize;
        let mut consumed = 0usize;
        if let Some(segm) = x.as_mut().pick_left() {
            // 段可能跨环末端分成多段；逐段喂给状态机，按 `read_count` 精确提交。
            while let Some(piece) = segm.first_segm_ref() {
                let manual = piece.into_manual_commit();
                let piece_len = manual.len();
                match machine.feed(&manual[..]) {
                    Ok(next) => {
                        let read = next.read_count();
                        if read > piece_len {
                            let _ = manual.commit(0usize);
                            break 'drive Err(DriverError::Contract);
                        }
                        let _ = manual.commit(read);
                        fed += piece_len;
                        consumed += read;
                        total += read;
                        if matches!(next, DecodeMachineStatus::Success { .. }) {
                            break 'drive Ok(());
                        }
                    }
                    Err(err) => {
                        let read = err.read();
                        if read > piece_len {
                            let _ = manual.commit(0usize);
                            break 'drive Err(DriverError::Contract);
                        }
                        let _ = manual.commit(read);
                        break 'drive Err(DriverError::Machine(err));
                    }
                }
            }
        }
        // 拿到数据却一个字节都没消费：状态机或驱动有 bug，避免忙等。
        if fed > 0 && consumed == 0 {
            break Err(DriverError::Contract);
        }
        if let Some(err) = x.pick_right() {
            let tag = err.err_tag();
            if tag.should_terminate() {
                // 取消与 EOF 在 abs_buff 的标签里是两个不同的值（`Cancelled` /
                // `Closing`），但 buffex 的设备错误会把「令牌取消」也映射成
                // `Closing`（`ConsumerError::Cancelled => ReadErrTag::Closing`），
                // 因此这里用令牌状态区分：令牌已取消 → Cancelled，否则才是 EOF。
                break Err(match tag {
                    ReadErrTag::Cancelled => DriverError::Cancelled,
                    ReadErrTag::Closing if cancel.is_cancelled() => DriverError::Cancelled,
                    ReadErrTag::Closing => DriverError::UnexpectedEof { sum: total },
                    _ => DriverError::Io(err),
                });
            }
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriverError::Contract),
        Err(err) => Err(err),
    }
}

/// 读取并解码**一条完整消息**（泛型 `abs_buff` 设备）。
///
/// `decoder` 按值传入（成功后再从它取出输出）；`reader` 是任意
/// `TrBuffRead<u8>` 设备；`cancel` 是任意取消令牌。成功返回 decoder 的输出，
/// 被取消返回 `DriverError::Cancelled`，输入提前结束返回
/// `DriverError::UnexpectedEof { sum }`。
///
/// 驱动只保证「一条消息」：成功时不会多读；取消/EOF 时消息不完整。
///
/// # Errors
///
/// * [`DriverError::Machine`](super::DriverError::Machine)：格式/状态机错误（带偏移）；
/// * [`DriverError::Io`](super::DriverError::Io)：设备/适配器错误；
/// * [`DriverError::Cancelled`](super::DriverError::Cancelled)：取消令牌触发；
/// * [`DriverError::UnexpectedEof`](super::DriverError::UnexpectedEof)：输入提前结束；
/// * [`DriverError::Contract`](super::DriverError::Contract)：驱动与状态机契约不符。
///
/// # Examples
///
/// 用 `SliceBuffRead` 内存设备驱动一个立即完成的 decoder（真实 decoder 来自格式
/// crate 或 derive 用户入口）：
///
/// ```
/// use abs_denco::{
///     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
///     driver::buffex::{self, NonCancellableToken, SliceBuffRead},
/// };
///
/// struct DoneDecoder;
///
/// impl TrDecoder<()> for DoneDecoder {
///     type Error = core::convert::Infallible;
///     type Machine<'a>
///         = DoneMachine
///     where
///         Self: 'a;
///     type Output = ();
///
///     fn machine(&mut self) -> Self::Machine<'_> {
///         DoneMachine
///     }
///
///     fn try_into_output(self) -> Result<(), Self> {
///         Ok(())
///     }
/// }
///
/// struct DoneMachine;
///
/// impl TrDecodeMachine for DoneMachine {
///     type Error = core::convert::Infallible;
///
///     fn feed(&mut self, _rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
///         Ok(DecodeMachineStatus::Success { read: 0, sum: 0 })
///     }
/// }
///
/// let bytes = [0u8; 0];
/// let mut reader = SliceBuffRead::new(&bytes[..]);
/// let () = buffex::block_on(buffex::decode(
///     DoneDecoder,
///     &mut reader,
///     NonCancellableToken::new(),
/// ))
/// .expect("零长消息无需输入");
/// ```
// 公开入口保持普通 `fn`（内部组装 gen_mcf2 生成的可取消 future），不写成
// `async fn`：取消令牌是显式入参、内部每个 await 都可取消（AGENTS #4）。
#[allow(clippy::manual_async_fn)]
#[allow(clippy::type_complexity)]
pub fn decode<'a, D, T, R, C>(
    decoder: D,
    reader: &'a mut R,
    cancel: C,
) -> impl Future<Output = Result<D::Output, DriverError<D::Error, <R as TrBuffTryRead<u8>>::Err>>>
where
    D: TrDecoder<T> + 'a,
    T: ?Sized + 'a,
    R: TrBuffRead<u8> + 'a,
    C: TrCancellationToken + 'a,
{
    async move {
        DecodeAsync::<'a, 'a, D, T, R>::new(
            decoder,
            reader,
            core::marker::PhantomData::<(&'a D, &'a T)>,
        )
        .may_cancel_with(cancel)
        .await
    }
}

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 编码一个值并写完所有字节（取消安全实现，`gen_may_cancel_future` 生成类型）。
///
/// 返回累计写入字节数。**不自动 flush/close**：泛型驱动不知道设备收尾语义，
/// 需要收尾的用户自行对 `W: TrBuffFlush` 调用 `flush_async`/`close_async`
/// （`driver::tokio` / `driver::compio` 的便捷入口已内置收尾）。
///
/// 写侧直接把设备借出的可写段交给状态机 `feed`，再按 `written` 手动提交，
/// 正常路径只有「状态机写入设备段」这一次写，没有额外的 machine→窗口→段拷贝。
#[gen_may_cancel_future(Encode, pub(crate), new(pub(crate)))]
async fn encode_driver_<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: &'a mut W,
    _outlive: core::marker::PhantomData<&'a T>,
    cancel: C,
) -> Result<usize, DriverError<E::Error, <W as TrBuffTryWrite<u8>>::Err>>
where
    T: ?Sized,
    E: TrEncoder<T>,
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
{
    let mut machine = encoder.machine();
    loop {
        if cancel.is_cancelled() {
            return Err(DriverError::Cancelled);
        }
        let st = machine.status().map_err(DriverError::Machine)?;
        if let Some(sum) = st.total_consumed() {
            return Ok(sum);
        }
        let demand = match st.needed_count() {
            Some(needed) if needed > 0 => Demand::no_more_than(needed),
            _ => Demand::no_more_than(usize::MAX),
        };
        let mut x = writer
            .write_async(&demand)
            .may_cancel_with(cancel.child_token())
            .await;
        let mut progressed = false;
        if let Some(segm) = x.as_mut().pick_left() {
            let mut had_segm = false;
            // 设备借出的空闲空间可能跨环末端分成多段；逐段直接写、逐段提交。
            while let Some(dst_segm) = segm.first_segm_mut() {
                had_segm = true;
                let mut manual = dst_segm.into_manual_commit();
                let segm_len = manual.len();
                // SAFETY: `MaybeUninit<u8>` 与 `u8` 布局相同，且段的 `[0, segm_len)`
                // 在地址空间中是同一段连续内存。`manual` 按值独占该段（父段视图已被
                // `into_manual_commit` 按值消费），在它被提交或丢弃前不存在其他别名；
                // `TrEncodeMachine::feed` 的输出缓冲契约只允许写 `[0, written)`，不会
                // 读取缓冲内容，因此把整段当作 `&mut [u8]` 交给状态机不会读到未初始化
                // 字节。未写入的槽位保持 `MaybeUninit` 未初始化状态，只有状态机报告
                // 的 `written` 才会在下方被提交。
                let out: &mut [u8] = unsafe {
                    let ptr = manual.deref_mut().as_mut_ptr().cast::<u8>();
                    core::slice::from_raw_parts_mut(ptr, segm_len)
                };
                match machine.feed(out) {
                    Ok(next) => {
                        let written = next.written_count();
                        if written > segm_len {
                            // SAFETY: 提交 0 个槽位 = 不把任何槽位标记为已初始化，
                            // 也不推进设备写位置；段视图随即 drop，未提交槽位仍为空闲。
                            let _ = unsafe { manual.commit_unchecked(0usize) };
                            return Err(DriverError::Contract);
                        }
                        // SAFETY: `feed` 的输出契约保证 `[0, written)` 已由状态机完整
                        // 初始化；`written <= segm_len` 已在上方校验，且这些槽位尚未
                        // 提交、无其他别名。提交后设备才会把它们当作已初始化的 `u8`
                        // 读取；`[written, segm_len)` 保持未初始化、不会被设备读取。
                        let _ = unsafe { manual.commit_unchecked(written) };
                        if written > 0usize {
                            progressed = true;
                        }
                        if let Some(sum) = next.total_consumed() {
                            return Ok(sum);
                        }
                        if written == 0usize {
                            // 设备借出了可写段却零进展：状态机违约（判据与 sync 驱动一致）。
                            return Err(DriverError::Contract);
                        }
                    }
                    Err(err) => {
                        // 错误也可能是「写了一半才发现」：有效前缀仍需交给设备。
                        let written = err.written();
                        if written > segm_len {
                            // SAFETY: 同上方，只提交 0 个槽位，不暴露未初始化字节。
                            let _ = unsafe { manual.commit_unchecked(0usize) };
                            return Err(DriverError::Contract);
                        }
                        // SAFETY: `TrEncodeError::written()` 是失败前已写出的有效前缀，
                        // 与 `feed` 一样保证 `[0, written)` 已初始化；只提交这一段，
                        // 其余槽位不提交。错误返回前段视图按值 drop，未提交部分仍空闲。
                        let _ = unsafe { manual.commit_unchecked(written) };
                        return Err(DriverError::Machine(err));
                    }
                }
            }
            if !had_segm {
                // 设备借出了段视图却没有可写段：契约破坏，避免忙等。
                return Err(DriverError::Contract);
            }
        }
        let mut had_err = false;
        if let Some(err) = x.pick_right() {
            let tag = err.err_tag();
            if tag.should_terminate() {
                // 同解码：`ProducerError::Cancelled` 的标签也是 `Closing`，用令牌状态区分。
                return Err(match tag {
                    WriteErrTag::Cancelled => DriverError::Cancelled,
                    WriteErrTag::Closing if cancel.is_cancelled() => DriverError::Cancelled,
                    _ => DriverError::Io(err),
                });
            }
            had_err = true;
        }
        // 状态机要求继续输出、设备也借出了段，却一个字节都没写：契约被破坏。
        if !progressed && !had_err {
            return Err(DriverError::Contract);
        }
    }
}

/// 编码一个值并把全部字节写进泛型 `abs_buff` 设备，返回累计字节数。
///
/// **不自动 flush/close**：泛型驱动不知道设备收尾语义，需要收尾的用户自行对
/// `W: TrBuffFlush` 调用 `flush_async`/`close_async`（`driver::tokio` /
/// `driver::compio` 的便捷入口已内置收尾）。
///
/// # 泛型锚点
///
/// `T` 只出现在 `E: TrEncoder<T>` 约束里：格式 wrapper（`JsonEncoder`/`MpEncoder`）
/// 是 `impl<G, T> TrEncoder<T>` 的 blanket 实现，`T` 无法从 `E` 反推，调用点需写
/// 一次自己的类型：`encode::<Record, _, _, _>(&mut encoder, &mut writer, token)`。
///
/// # Errors
///
/// * [`DriverError::Machine`](super::DriverError::Machine)：格式/状态机错误（带偏移）；
/// * [`DriverError::Io`](super::DriverError::Io)：设备/适配器错误；
/// * [`DriverError::Cancelled`](super::DriverError::Cancelled)：取消令牌触发；
/// * [`DriverError::Contract`](super::DriverError::Contract)：驱动与状态机契约不符。
///
/// # Examples
///
/// 用 `SliceBuffWrite` 内存设备驱动一个不产生字节的 encoder：
///
/// ```
/// use abs_denco::{
///     driver::buffex::{self, NonCancellableToken, SliceBuffWrite},
///     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// };
///
/// struct EmptyEncoder;
///
/// impl TrEncoder<[u8]> for EmptyEncoder {
///     type Error = core::convert::Infallible;
///     type Machine<'a>
///         = EmptyMachine
///     where
///         Self: 'a;
///
///     fn machine(&mut self) -> Self::Machine<'_> {
///         EmptyMachine
///     }
/// }
///
/// struct EmptyMachine;
///
/// impl TrEncodeMachine for EmptyMachine {
///     type Error = core::convert::Infallible;
///
///     fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
///         Ok(EncodeMachineStatus::Success { written: 0, sum: 0 })
///     }
/// }
///
/// let mut storage = [0u8; 8];
/// let mut writer = SliceBuffWrite::new(&mut storage[..]);
/// let n = buffex::block_on(buffex::encode::<[u8], _, _, _>(
///     &mut EmptyEncoder,
///     &mut writer,
///     NonCancellableToken::new(),
/// ))
/// .expect("编码");
/// assert_eq!(n, 0usize);
/// ```
// 同 `decode`：保持普通 `fn` 返回可取消 future，而不是 `async fn`。
#[allow(clippy::manual_async_fn)]
#[allow(clippy::type_complexity)]
pub fn encode<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: &'a mut W,
    cancel: C,
) -> impl Future<Output = Result<usize, DriverError<E::Error, <W as TrBuffTryWrite<u8>>::Err>>>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: TrBuffWrite<u8> + 'a,
    C: TrCancellationToken + 'a,
{
    async move {
        EncodeAsync::<'a, 'a, T, E, W>::new(encoder, writer, core::marker::PhantomData::<&'a T>)
            .may_cancel_with(cancel)
            .await
    }
}

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 无 runtime 执行器
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 用 noop waker 把「永远立即就绪」的 future 轮询到完成。
///
/// 用途：`SliceBuffRead` / `SliceBuffWrite` 等内存设备的 future 每次 poll 都
/// 立即就绪，因此**没有 async runtime** 也能驱动 [`decode`]/[`encode`]。
///
/// 本函数只用 `core`（[`core::task::Waker::noop`]），因此 `no_std` 可用；它不
/// 依赖 `std`，所以与 `driver-buffex` 的 no_std 边界一致。
///
/// **不要**用它驱动真实 IO 的 future（tokio/compio 适配器会 Pending，本函数会
/// 空转到上限后 panic）；真实运行时请用该运行时的 `block_on`。
///
/// # Panics
///
/// future 在 `MAX_POLLS_`（16384）次轮询后仍未完成时 panic：用于尽早暴露「误用
/// 真实 IO future」而不是静默挂起。
///
/// # Examples
///
/// ```
/// use core::future::ready;
///
/// use abs_denco::driver::buffex::block_on;
///
/// assert_eq!(block_on(ready(7usize)), 7usize);
/// ```
pub fn block_on<F>(future: F) -> F::Output
where
    F: Future,
{
    let mut future = core::pin::pin!(future);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    for _ in 0usize..MAX_POLLS_ {
        if let core::task::Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!(
        "driver::buffex::block_on: future 在 {MAX_POLLS_} 次轮询内未完成（只能用于永远就绪的内存设备）"
    );
}
