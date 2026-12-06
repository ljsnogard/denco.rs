//! compio 驱动的独立实现（feature = `driver-compio`）。
//!
//! 本模块**直接**对 [`compio::io::AsyncRead`] / [`compio::io::AsyncWrite`] 设备写
//! 驱动循环，不依赖 `abs_buff`、不构造任何环形缓冲适配器，因此启用
//! `driver-compio` 不会把 `abs_buff` 带进依赖图（feature 真隔离，见
//! [`crate::driver`] 的 feature 表）。
//!
//! # 形状：设备侧扩展 trait + 命名 `*Async`
//!
//! * [`XtReadDecode::decode_async`] → [`CompioReadDecodeAsync`]；
//! * [`XtWriteEncode::encode_async`] → [`CompioWriteEncodeAsync`]（写完 `flush`）；
//! * [`XtWriteEncode::encode_close_async`] → [`CompioWriteEncodeCloseAsync`]
//!   （写完 `flush` + `shutdown`，对端读到 EOF）。
//!
//! 方法签名里**没有取消令牌**：返回的 `*Async` 实现了
//! [`TrMayCancel`](abs_cancel::TrMayCancel)，由调用方选择路径——
//! `.await` 不可取消，`.may_cancel_with(token).await` 可取消（AGENTS #4）。
//!
//! # 窗口缓冲由调用方提供（完成式 IO 转移所有权）
//!
//! compio 的 IO 是**完成式**的：缓冲区随操作交给 runtime，完成后退还。因此窗口
//! 参数是 `B: compio::buf::IoBufMut`，按值传入并被 future 消费（`[u8; N]` /
//! `Vec<u8>` / `Box<[u8]>` 等）。驱动自身不做堆分配；空缓冲在「需要进展」时返回
//! [`DriverError::Contract`](super::DriverError::Contract)。
//!
//! 读侧把设备读到的字节保留在调用方的 `B` 里（未消费的尾巴留在已初始化前缀），
//! 用 `copy_within` + 缩短长度代替内部 `Vec` carry；写侧先 `ensure_init` 一次把
//! 调用方缓冲初始化，再把整段交给状态机 `feed`。
//!
//! # 与 runtime 的关系
//!
//! * 设备按 `&mut` 借用；**不 spawn** 任何任务；
//! * 必须在**运行中的 compio runtime** 内 `.await`；future 不是 `Send`、绑定本
//!   线程 runtime；
//! * 内部不构造适配器，因此没有「初始化失败」这一类错误。
//!
//! # 取消与收尾
//!
//! 内部每个设备 await 点用
//! `device_future.ok_or(cancel.child_token().cancellation())`（`abs_cancel` 的
//! [`XtOkOr`]）与令牌竞速，循环头再查 `is_cancelled()` 快速失败；令牌触发时返回
//! [`DriverError::Cancelled`](super::DriverError::Cancelled)，不 panic、不静默挂起。
//! 被取消时 decoder/encoder 与调用方缓冲随 future 释放，不能续读/续写。
//!
//! 写侧收尾：`encode_async` 只 `flush`；`encode_close_async` 额外 `shutdown`。
//!
//! # 命名提示
//!
//! 模块名与 `compio` crate 同名，会遮蔽 extern crate 路径；建议别名导入
//! `use abs_denco::driver::compio as compio_driver;`。

use compio::{
    buf::{BufResult, IoBufMut},
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
};

use abs_cancel::{TrCancellationToken, ok_or::XtOkOr};
use gen_mcf2::gen_may_cancel_future;

use super::error_::DriverError;
use crate::{
    de::{TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 为所有 compio `AsyncRead` 设备提供的解码扩展。
///
/// # Examples
///
/// 在 compio runtime 内从空设备解码一条零长消息（最小 `DoneDecoder` 只用于演示
/// 入口形状；真实 decoder 来自格式 crate 或 derive 用户入口）：
///
/// ```no_run
/// use abs_denco::{
///     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
///     driver::compio::XtReadDecode,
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
/// #[compio::main]
/// async fn main() {
///     let mut reader = compio::io::null();
///     // 缓冲按值传入，被 future 消费；可取消路径为 `.may_cancel_with(token).await`。
///     let () = reader
///         .decode_async(DoneDecoder, [0u8; 8])
///         .await
///         .expect("零长消息无需输入");
/// }
/// ```
pub trait XtReadDecode: AsyncRead + Sized {
    /// 读取并解码一条完整消息，返回命名的可取消任务。
    ///
    /// `buffer` 是调用方提供的窗口缓冲（`IoBufMut`），按值传入并被 future 消费。
    ///
    /// # Errors
    ///
    /// 返回的 future 以 [`DriverError`](super::DriverError) 报告失败：
    /// * [`DriverError::Machine`]：格式/状态机错误（带偏移）；
    /// * [`DriverError::Io`]：设备读错误；
    /// * [`DriverError::Cancelled`]：取消令牌触发；
    /// * [`DriverError::UnexpectedEof`]：消息完成前对端关闭（`sum` 为已消费字节数）；
    /// * [`DriverError::Contract`]：驱动与状态机契约被破坏（机器 bug 或空缓冲）。
    ///
    /// # Panics
    ///
    /// 不在 compio runtime 内轮询时，拒绝由 compio 自身的运行时检查负责（本模块
    /// 不做额外判定，也不返回初始化错误）。
    fn decode_async<'f, D, T, B>(
        &'f mut self,
        decoder: D,
        buffer: B,
    ) -> CompioReadDecodeAsync<'f, 'f, Self, D, T, B>
    where
        D: 'f + TrDecoder<T>,
        T: 'f + ?Sized,
        B: IoBufMut,
    {
        CompioReadDecodeAsync::new(self, decoder, buffer)
    }
}

impl<R> XtReadDecode for R where R: AsyncRead + Sized {}

/// 读取并解码一条完整消息（`gen_may_cancel_future` 生成公开的
/// [`CompioReadDecodeAsync`]）。
#[gen_may_cancel_future(CompioReadDecode, pub, new(pub(crate)))]
async fn compio_read_decode_async_<'a, R, D, T, B, C>(
    reader: &'a mut R,
    mut decoder: D,
    buffer: B,
    cancel: C,
) -> Result<D::Output, DriverError<D::Error, std::io::Error>>
where
    R: 'a + AsyncRead,
    D: 'a + TrDecoder<T>,
    T: 'a + ?Sized,
    B: IoBufMut,
    C: TrCancellationToken,
{
    // 缓冲区按值在 `Option` 里传递：`append` 会取走它、完成后退还；取消时 runtime
    // 侧会丢弃未完成的缓冲，本函数随 future 一起结束。
    let mut buffer = Some(buffer);
    // 调用方缓冲只作为「窗口」使用，初始长度被忽略（`vec![0u8; N]` / `[u8; N]`
    // 都会以满长度传入）。把长度清 0 后，`append` 才能从容量开头开始读。
    // SAFETY: 缩短长度不会向调用方暴露未初始化内存，只是丢弃旧窗口内容。
    unsafe {
        buffer
            .as_mut()
            .expect("缓冲在函数开始时存在")
            .set_len(0usize)
    };
    let mut total = 0usize;
    let mut machine = decoder.machine();
    let outcome = 'drive: loop {
        // 取消的快速失败路径：即使上一轮设备 future 已完成，也先响应令牌（AGENTS #4）。
        if cancel.is_cancelled() {
            break Err(DriverError::Cancelled);
        }
        let st = machine.status().map_err(DriverError::Machine)?;
        if st.total_consumed().is_some() {
            break Ok(());
        }
        let buf = buffer.as_mut().expect("缓冲在循环内始终存在");
        let capacity = buf.buf_capacity();
        if capacity == 0usize {
            // 空缓冲提供不了任何输入；`append` 空操作会返回 0，继续会被误判成 EOF。
            break Err(DriverError::Contract);
        }
        if buf.buf_len() == capacity {
            // 未消费的尾巴占满窗口、机器却仍要输入：无法再 append，判契约破坏。
            break Err(DriverError::Contract);
        }
        let taken = buffer.take().expect("缓冲在循环内始终存在");
        let BufResult(res, buf) = match reader
            .append(taken)
            .ok_or(cancel.child_token().cancellation())
            .await
        {
            Ok(x) => x,
            // 取消时设备 future 被丢弃，缓冲随 compio runtime 的取消流程释放。
            Err(_) => break Err(DriverError::Cancelled),
        };
        buffer = Some(buf);
        let n = res.map_err(DriverError::Io)?;
        if n == 0usize {
            // 设备 EOF：消息未完成，`sum` 是状态机已消费的字节数。
            break Err(DriverError::UnexpectedEof { sum: total });
        }
        let buf = buffer.as_mut().expect("缓冲在循环内始终存在");
        let mut consumed = 0usize;
        // compio 的 `read` 只写缓冲区开头，因此未消费的尾巴必须留在 `buf` 里：
        // `append` 会接着未初始化前缀继续读，这里只把已消费前缀移掉。
        loop {
            let len = buf.buf_len();
            let st = machine.feed(buf.as_init()).map_err(DriverError::Machine)?;
            let read = st.read_count();
            if read > len {
                break 'drive Err(DriverError::Contract);
            }
            total += read;
            if read > 0usize {
                buf.as_mut_slice().copy_within(read..len, 0);
                // SAFETY: `copy_within` 已把未消费的 `[read, len)` 搬到开头，
                // `[0, len - read)` 保持已初始化；缩短长度只丢弃尾部字节，
                // 不会向调用方暴露未初始化内存。
                unsafe { buf.set_len(len - read) };
                consumed += read;
            }
            if st.total_consumed().is_some() {
                break 'drive Ok(());
            }
            // 这一轮机器零进展（需要更多输入）或输入已全部消费：回到外层继续读设备。
            if read == 0usize || buf.buf_len() == 0usize {
                break;
            }
        }
        // 窗口被未消费输入占满、这一轮机器却零进展：继续 append 无处可写。
        if consumed == 0usize && buf.buf_len() == capacity {
            break Err(DriverError::Contract);
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriverError::Contract),
        Err(err) => Err(err),
    }
}

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 为所有 compio `AsyncWrite` 设备提供的编码扩展。
///
/// `encode_async` 写完 `flush`；`encode_close_async` 额外 `shutdown` 写半部。
///
/// # Examples
///
/// 在 compio runtime 内编码一个零长值并关闭写半部：
///
/// ```no_run
/// use abs_denco::{
///     driver::compio::XtWriteEncode,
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
///     fn machine(&mut self) -> Self::Machine<'_> {
///         EmptyMachine
///     }
/// }
///
/// struct EmptyMachine;
///
/// impl TrEncodeMachine for EmptyMachine {
///     type Error = core::convert::Infallible;
///     fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
///         Ok(EncodeMachineStatus::Success { written: 0, sum: 0 })
///     }
/// }
///
/// #[compio::main]
/// async fn main() {
///     let mut writer = compio::io::null();
///     let n = writer
///         .encode_close_async::<_, [u8], _>(&mut EmptyEncoder, [0u8; 8])
///         .await
///         .expect("编码并关闭");
///     assert_eq!(n, 0usize);
/// }
/// ```
pub trait XtWriteEncode: AsyncWrite + Sized {
    /// 编码一个值并写进设备，随后 `flush`，返回累计字节数。
    ///
    /// `buffer` 是调用方提供的窗口缓冲（`IoBufMut`），按值传入并被 future 消费。
    ///
    /// # Errors
    ///
    /// * [`DriverError::Machine`]：格式/状态机错误（`err.written()` 之前的前缀已写出）；
    /// * [`DriverError::Io`]：设备写 / flush 错误；
    /// * [`DriverError::Cancelled`]：取消令牌触发；
    /// * [`DriverError::Contract`]：状态机在有输出空间时零进展（机器 bug）。
    fn encode_async<'f, E, T, B>(
        &'f mut self,
        encoder: &'f mut E,
        buffer: B,
    ) -> CompioWriteEncodeAsync<'f, 'f, Self, E, T, B>
    where
        E: 'f + TrEncoder<T>,
        T: 'f + ?Sized,
        B: IoBufMut,
    {
        CompioWriteEncodeAsync::new(self, encoder, buffer)
    }

    /// 同 [`Self::encode_async`]，但在 `flush` 后 `shutdown` 写半部，让对端读到 EOF。
    ///
    /// # Errors
    ///
    /// 同 [`Self::encode_async`]；`shutdown` 失败映射为 [`DriverError::Io`]。
    fn encode_close_async<'f, E, T, B>(
        &'f mut self,
        encoder: &'f mut E,
        buffer: B,
    ) -> CompioWriteEncodeCloseAsync<'f, 'f, Self, E, T, B>
    where
        E: 'f + TrEncoder<T>,
        T: 'f + ?Sized,
        B: IoBufMut,
    {
        CompioWriteEncodeCloseAsync::new(self, encoder, buffer)
    }
}

impl<W> XtWriteEncode for W where W: AsyncWrite + Sized {}

/// 编码一个值并写进 compio 设备后 `flush`（`gen_may_cancel_future` 生成公开的
/// [`CompioWriteEncodeAsync`]）。
#[gen_may_cancel_future(CompioWriteEncode, pub, new(pub(crate)))]
async fn compio_write_encode_async_<'a, W, E, T, B, C>(
    writer: &'a mut W,
    encoder: &'a mut E,
    buffer: B,
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    W: 'a + AsyncWrite,
    E: 'a + TrEncoder<T>,
    T: 'a + ?Sized,
    B: IoBufMut,
    C: TrCancellationToken,
{
    encode_impl_(writer, encoder, buffer, false, cancel).await
}

/// 编码一个值并写进 compio 设备后 `flush` + `shutdown`
/// （`gen_may_cancel_future` 生成公开的 [`CompioWriteEncodeCloseAsync`]）。
#[gen_may_cancel_future(CompioWriteEncodeClose, pub, new(pub(crate)))]
async fn compio_write_encode_close_async_<'a, W, E, T, B, C>(
    writer: &'a mut W,
    encoder: &'a mut E,
    buffer: B,
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    W: 'a + AsyncWrite,
    E: 'a + TrEncoder<T>,
    T: 'a + ?Sized,
    B: IoBufMut,
    C: TrCancellationToken,
{
    encode_impl_(writer, encoder, buffer, true, cancel).await
}

/// `encode_async` / `encode_close_async` 的公共实现。
async fn encode_impl_<'a, W, E, T, B, C>(
    writer: &'a mut W,
    encoder: &'a mut E,
    mut buffer: B,
    close: bool,
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    W: 'a + AsyncWrite,
    E: 'a + TrEncoder<T>,
    T: 'a + ?Sized,
    B: IoBufMut,
    C: TrCancellationToken,
{
    // 状态机 `feed` 的输出参数是 `&mut [u8]`（已初始化），而 `IoBufMut` 的容量
    // 可能处于未初始化状态：调用一次 `ensure_init` 把整块窗口初始化，之后每轮
    // 都可以直接使用 `as_mut_slice()`，不必把 `MaybeUninit` 重新解释成 `u8`。
    let capacity = buffer.ensure_init().len();
    // SAFETY: `ensure_init` 已初始化 `[0, capacity)` 的全部字节，把长度设为容量
    // 不会向状态机暴露未初始化内存。
    unsafe { buffer.set_len(capacity) };
    let mut buffer = Some(buffer);
    let mut machine = encoder.machine();
    loop {
        // 同解码：每个循环头先响应取消（AGENTS #4）。
        if cancel.is_cancelled() {
            return Err(DriverError::Cancelled);
        }
        let buf = buffer.as_mut().expect("缓冲在循环内始终存在");
        match machine.feed(buf.as_mut_slice()) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                if written == 0usize || written > capacity {
                    return Err(DriverError::Contract);
                }
                write_prefixed_::<E::Error, _, _, _>(
                    writer,
                    &mut buffer,
                    capacity,
                    written,
                    &cancel,
                )
                .await?;
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
                if written > capacity {
                    return Err(DriverError::Contract);
                }
                write_prefixed_::<E::Error, _, _, _>(
                    writer,
                    &mut buffer,
                    capacity,
                    written,
                    &cancel,
                )
                .await?;
                flush_(writer, &cancel).await?;
                if close {
                    shutdown_(writer, &cancel).await?;
                }
                return Ok(sum);
            }
            Err(err) => {
                // 错误也可能是「写了一半才发现」：有效前缀仍需交给设备。
                let written = err.written();
                if written > 0usize && written <= capacity {
                    write_prefixed_::<E::Error, _, _, _>(
                        writer,
                        &mut buffer,
                        capacity,
                        written,
                        &cancel,
                    )
                    .await?;
                }
                return Err(DriverError::Machine(err));
            }
        }
    }
}

/// 把窗口的前 `written` 个字节交给 compio 设备写完，完成后把窗口恢复为整容量。
///
/// 取消时设备 future 被丢弃，缓冲随 compio runtime 的取消流程释放（`Option` 保持
/// `None`，调用方随即返回 `Cancelled`）。
async fn write_prefixed_<TyMachineErr, W, B, C>(
    writer: &mut W,
    buffer: &mut Option<B>,
    capacity: usize,
    written: usize,
    cancel: &C,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite,
    B: IoBufMut,
    C: TrCancellationToken + ?Sized,
{
    let mut buf = buffer.take().expect("缓冲在循环内始终存在");
    // SAFETY: 调用方保证 `written <= capacity`，且状态机 `feed` 的输出契约保证
    // `[0, written)` 已初始化；缩短长度只暴露该前缀。
    unsafe { buf.set_len(written) };
    let BufResult(res, mut buf) = match writer
        .write_all(buf)
        .ok_or(cancel.child_token().cancellation())
        .await
    {
        Ok(x) => x,
        Err(_) => return Err(DriverError::Cancelled),
    };
    match res {
        Ok(()) => {
            // SAFETY: 进入编码循环前已 `ensure_init` 整块容量，这些字节仍然初始化；
            // 恢复整容量供下一轮 `feed` 使用。
            unsafe { buf.set_len(capacity) };
            buffer.replace(buf);
            Ok(())
        }
        Err(err) => {
            buffer.replace(buf);
            Err(DriverError::Io(err))
        }
    }
}

/// flush compio 设备（与取消令牌竞速）。
async fn flush_<TyMachineErr, W, C>(
    writer: &mut W,
    cancel: &C,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite,
    C: TrCancellationToken + ?Sized,
{
    match writer
        .flush()
        .ok_or(cancel.child_token().cancellation())
        .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(DriverError::Io(err)),
        Err(_) => Err(DriverError::Cancelled),
    }
}

/// shutdown compio 设备写半部（与取消令牌竞速）。
async fn shutdown_<TyMachineErr, W, C>(
    writer: &mut W,
    cancel: &C,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite,
    C: TrCancellationToken + ?Sized,
{
    match writer
        .shutdown()
        .ok_or(cancel.child_token().cancellation())
        .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(DriverError::Io(err)),
        Err(_) => Err(DriverError::Cancelled),
    }
}
