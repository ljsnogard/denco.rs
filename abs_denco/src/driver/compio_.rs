//! compio 驱动的独立实现（feature = `driver-compio`）。
//!
//! 本模块**直接**对 [`compio::io::AsyncRead`] / [`compio::io::AsyncWrite`] 设备写
//! 驱动循环：内部只有一块本地窗口（[`DEFAULT_WINDOW`] 字节，可经 `*_with_window`
//! 调整），读 → `machine.feed(&input)`，或 `machine.feed(&mut out)` →
//! `write_all`。不依赖 `abs_buff`、不构造任何环形缓冲适配器，因此启用
//! `driver-compio` 不会把 `abs_buff` 带进依赖图（feature 真隔离，见
//! [`crate::driver`] 的 feature 表）。
//!
//! # 与 compio 完成式 IO 的关系（与 tokio 的关键差异）
//!
//! * compio 的读写是**完成式**：`read(buf)` / `write_all(buf)` 取得缓冲区
//!   **所有权**，把缓冲区随操作提交给 runtime，完成后随 `BufResult` 归还。因此
//!   读侧用一块自有的 `Vec<u8>` 窗口，每轮 `read` 归还后取回；未消费的尾巴保留在
//!   本地 `carry` 缓冲里（compio 的 `read` 总是写缓冲区**开头**，不能再读进
//!   `&mut buf[filled..]`）。
//! * **必须在运行中的 compio runtime 内 `.await`**（完成式操作需要 runtime 的
//!   proactor；runtime 外轮询会 panic/挂起）；
//! * **不 spawn** 任何任务（不做后台泵）：驱动 future 自己就是全部状态机；
//!   future 不是 `Send`、绑定本线程 runtime；
//! * 设备不再要求 `'static`：future 直接按值持有设备，没有后台任务借用它。
//!
//! # 取消（AGENTS #4）
//!
//! 公开入口都接收任意 [`TrCancellationToken`]：公开函数是普通 `fn`、返回
//! `gen_mcf2::gen_may_cancel_future` 生成的可取消 future（生成类型私有）；内部每个
//! 设备 await 点都与令牌的 `cancellation()` 竞速（compio 原生 future 不实现
//! `TrMayCancel`，见 `driver::cancel_`），循环头再查 `is_cancelled()` 快速失败。
//! 令牌触发时返回 [`DriverError::Cancelled`]，不 panic、不静默挂起。竞速失败时
//! 丢弃的完成式 future 会向 runtime 发起取消：缓冲区由 runtime 持有到操作真正
//! 结束，因此不会出现「缓冲区已释放、内核仍在写」的悬垂。
//!
//! # 收尾语义
//!
//! * [`encode`] 写完所有字节后 `flush`（compio 设备通常无用户态缓冲，但语义上
//!   保证数据到达设备），**不**关闭写半部；
//! * [`encode_close`] 在 flush 基础上 `shutdown`（关闭写半部），对端读到 EOF；
//! * 解码侧读到对端 EOF（`read` 返回 0）时合成
//!   [`DriverError::UnexpectedEof`]（`sum` 是已消费字节数）。
//!
//! # 命名提示
//!
//! 模块名与 `compio` crate 同名，会遮蔽 extern crate 路径；建议别名导入
//! `use abs_denco::driver::compio as compio_driver;`（本模块文档与测试均按此写法）。

use core::{future::Future, marker::PhantomData};

use compio::{
    buf::{BufResult, IntoInner, IoBuf},
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
};

use abs_cancel::{TrCancellationToken, TrMayCancel};
use gen_mcf2::gen_may_cancel_future;

use crate::{
    de::{TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};

use super::{cancel_::cancel_or_, error_::DriverError};

pub use abs_cancel::{CancelledToken, NonCancellableToken};

/// 默认本地窗口大小（字节）。
///
/// 它只是「每次从设备读 / 每次喂给状态机的最大字节数」，不改变语义；1 字节窗口
/// 用于回归分窗路径（`*_with_window(..., 1)`）。
pub const DEFAULT_WINDOW: usize = 8192usize;

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 读取并解码一条完整消息（取消安全实现，`gen_may_cancel_future` 生成类型）。
#[gen_may_cancel_future(Decode, pub(crate), new(pub(crate)))]
async fn decode_driver_<'a, D, T, R, C>(
    mut decoder: D,
    mut reader: R,
    _outlive: PhantomData<(&'a D, &'a T, &'a R)>,
    window: usize,
    cancel: C,
) -> Result<D::Output, DriverError<D::Error, std::io::Error>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: AsyncRead,
    C: TrCancellationToken,
{
    let window = window.max(1usize);
    // `io_buf`：提交给 compio `read` 的自有窗口（完成后归还，长度被设备改写为已读字节数）。
    let mut io_buf = alloc::vec![0u8; window];
    // `carry`：状态机尚未消费的输入尾巴。compio 的 `read` 只写缓冲区开头，因此不能
    // 像同步驱动那样「append 到窗口尾部」；每轮把新读到的字节追加到 carry 再喂机器。
    let mut carry: alloc::vec::Vec<u8> = alloc::vec::Vec::with_capacity(window);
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
        let BufResult(res, next_io) = cancel_or_(reader.read(io_buf), &cancel)
            .await
            .map_err(|_| DriverError::Cancelled)?;
        io_buf = next_io;
        let n = res.map_err(DriverError::Io)?;
        if n == 0usize {
            // 设备 EOF：消息未完成，`sum` 是状态机已消费的字节数。
            break Err(DriverError::UnexpectedEof { sum: total });
        }
        carry.extend_from_slice(&io_buf[..n]);
        // 逐轮喂 carry：机器可能一次消费不完（`Progress` 的 read 可能小于输入）；
        // 消费掉的字节立刻从 carry 头部移除，剩余部分等下一轮新数据。
        let mut consumed = 0usize;
        loop {
            let st = machine.feed(&carry).map_err(DriverError::Machine)?;
            let read = st.read_count();
            if read > carry.len() {
                break 'drive Err(DriverError::Contract);
            }
            total += read;
            if read > 0usize {
                carry.drain(..read);
                consumed += read;
            }
            if st.total_consumed().is_some() {
                break 'drive Ok(());
            }
            // 这一轮机器零进展（需要更多输入）或输入已全部消费：回到外层继续读设备。
            if read == 0usize || carry.is_empty() {
                break;
            }
        }
        // carry 已积到窗口上限、机器却一个字节都没消费：继续读只会无限增长本地缓冲，
        // 判定契约破坏（与同步驱动「窗口满却零进展」的判据一致）。
        if consumed == 0usize && carry.len() >= window {
            break Err(DriverError::Contract);
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriverError::Contract),
        Err(err) => Err(err),
    }
}

/// 从 compio 读设备读取并解码**一条完整消息**（默认 [`DEFAULT_WINDOW`] 窗口）。
///
/// `reader` 按值传入（例如 `UnixStream::into_split()` 的读半部）；必须在运行中的
/// compio runtime 内 `.await`。成功返回 decoder 的输出；成功时不读取下一条消息；
/// 取消 / EOF 时消息不完整。
///
/// # Errors
///
/// * [`DriverError::Machine`]：格式/状态机错误（错误自身带 `read()` / `sum()` 偏移）；
/// * [`DriverError::Io`]：设备读错误；
/// * [`DriverError::Cancelled`]：取消令牌触发；
/// * [`DriverError::UnexpectedEof`]：消息完成前对端关闭（`sum` 为已消费字节数）；
/// * [`DriverError::Contract`]：驱动与状态机契约被破坏（机器 bug）。
///
/// # Panics
///
/// 不在 compio runtime 内轮询时，拒绝由 compio 自身的运行时检查负责（本模块不做
/// 额外判定，也不再返回初始化错误）。
///
/// # Examples
///
/// 在 compio runtime 内从空设备解码一条零长消息（最小 `DoneDecoder` 只用于演示
/// 入口形状；真实 decoder 来自格式 crate 或 derive 用户入口）：
///
/// ```no_run
/// use abs_denco::{
///     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
///     driver::compio as compio_driver,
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
///     let () = compio_driver::decode(
///         DoneDecoder,
///         compio::io::null(),
///         compio_driver::NonCancellableToken::new(),
///     )
///     .await
///     .expect("零长消息无需输入");
/// }
/// ```
// 公开入口保持普通 `fn`（组装 gen_mcf2 生成的可取消 future），不写成 `async fn`：
// 取消令牌是显式入参、内部每个 await 点都可取消（AGENTS #4）。
#[allow(clippy::manual_async_fn)]
pub fn decode<'a, D, T, R, C>(
    decoder: D,
    reader: R,
    cancel: C,
) -> impl Future<Output = Result<D::Output, DriverError<D::Error, std::io::Error>>>
where
    D: TrDecoder<T> + 'a,
    T: ?Sized + 'a,
    R: AsyncRead + 'a,
    C: TrCancellationToken + 'a,
{
    async move {
        DecodeAsync::new(
            decoder,
            reader,
            PhantomData::<(&'a D, &'a T, &'a R)>,
            DEFAULT_WINDOW,
        )
        .may_cancel_with(cancel)
        .await
    }
}

/// 同 [`decode`]，但用 `window` 指定本地窗口字节数（`0` 按 `1` 处理）。
///
/// # Errors
///
/// 同 [`decode`]。
///
/// # Examples
///
/// ```no_run
/// # use abs_denco::{
/// #     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
/// #     driver::compio as compio_driver,
/// # };
/// # struct DoneDecoder;
/// # impl TrDecoder<()> for DoneDecoder {
/// #     type Error = core::convert::Infallible;
/// #     type Machine<'a> = DoneMachine where Self: 'a;
/// #     type Output = ();
/// #     fn machine(&mut self) -> Self::Machine<'_> { DoneMachine }
/// #     fn try_into_output(self) -> Result<(), Self> { Ok(()) }
/// # }
/// # struct DoneMachine;
/// # impl TrDecodeMachine for DoneMachine {
/// #     type Error = core::convert::Infallible;
/// #     fn feed(&mut self, _rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
/// #         Ok(DecodeMachineStatus::Success { read: 0, sum: 0 })
/// #     }
/// # }
/// #[compio::main]
/// async fn main() {
///     let () = compio_driver::decode_with_window(
///         DoneDecoder,
///         compio::io::null(),
///         1usize,
///         compio_driver::NonCancellableToken::new(),
///     )
///     .await
///     .expect("1 字节窗口解码");
/// }
/// ```
#[allow(clippy::manual_async_fn)]
pub fn decode_with_window<'a, D, T, R, C>(
    decoder: D,
    reader: R,
    window: usize,
    cancel: C,
) -> impl Future<Output = Result<D::Output, DriverError<D::Error, std::io::Error>>>
where
    D: TrDecoder<T> + 'a,
    T: ?Sized + 'a,
    R: AsyncRead + 'a,
    C: TrCancellationToken + 'a,
{
    async move {
        DecodeAsync::new(
            decoder,
            reader,
            PhantomData::<(&'a D, &'a T, &'a R)>,
            window,
        )
        .may_cancel_with(cancel)
        .await
    }
}

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 把窗口里的前 `written` 个字节完整写进 compio 设备（与取消令牌竞速）。
///
/// 完成式 `write_all` 会取走缓冲区所有权，完成后经 `BufResult` 归还；这里把窗口
/// `Vec` 临时移出，写完再放回，避免每次 `feed` 都重新分配。
async fn write_all_<TyMachineErr, W, C>(
    writer: &mut W,
    window: &mut alloc::vec::Vec<u8>,
    written: usize,
    cancel: &C,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite,
    C: TrCancellationToken + ?Sized,
{
    // `written` 由调用方保证 <= window.len()（状态机契约）。
    let buf = core::mem::take(window);
    let BufResult(res, part) = cancel_or_(writer.write_all(buf.slice(..written)), cancel)
        .await
        .map_err(|_| DriverError::Cancelled)?;
    *window = part.into_inner();
    res.map_err(DriverError::Io)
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
    cancel_or_(writer.flush(), cancel)
        .await
        .map_err(|_| DriverError::Cancelled)?
        .map_err(DriverError::Io)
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
    cancel_or_(writer.shutdown(), cancel)
        .await
        .map_err(|_| DriverError::Cancelled)?
        .map_err(DriverError::Io)
}

/// 编码一个值并写进 compio 设备（取消安全实现，`gen_may_cancel_future` 生成类型）。
#[gen_may_cancel_future(Encode, pub(crate), new(pub(crate)))]
async fn encode_driver_<'a, T, E, W, C>(
    encoder: &'a mut E,
    mut writer: W,
    window: usize,
    close: bool,
    _outlive: PhantomData<&'a T>,
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    T: ?Sized + 'a,
    E: TrEncoder<T>,
    W: AsyncWrite + 'a,
    C: TrCancellationToken,
{
    let window = window.max(1usize);
    let mut buf = alloc::vec![0u8; window];
    let mut machine = encoder.machine();
    loop {
        // 同解码：每个循环头先响应取消（AGENTS #4）。
        if cancel.is_cancelled() {
            return Err(DriverError::Cancelled);
        }
        match machine.feed(&mut buf) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                if written == 0usize || written > buf.len() {
                    return Err(DriverError::Contract);
                }
                write_all_(&mut writer, &mut buf, written, &cancel).await?;
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
                if written > buf.len() {
                    return Err(DriverError::Contract);
                }
                write_all_(&mut writer, &mut buf, written, &cancel).await?;
                flush_(&mut writer, &cancel).await?;
                if close {
                    shutdown_(&mut writer, &cancel).await?;
                }
                return Ok(sum);
            }
            Err(err) => {
                // 错误也可能是「写了一半才发现」：有效前缀仍需交给设备。
                let written = err.written();
                if written > 0usize && written <= buf.len() {
                    write_all_(&mut writer, &mut buf, written, &cancel).await?;
                }
                return Err(DriverError::Machine(err));
            }
        }
    }
}

/// 从 compio 写设备编码一个值并 **flush**（不关闭写半部），返回累计字节数。
///
/// 编码侧 `T` 需要一次锚点（格式 wrapper 是 blanket 实现）：
/// `encode::<Record, _, _, _>(&mut encoder, writer, token)`。
///
/// # Errors
///
/// * [`DriverError::Machine`]：格式/状态机错误（`err.written()` 之前的前缀已写出）；
/// * [`DriverError::Io`]：设备写 / flush 错误；
/// * [`DriverError::Cancelled`]：取消令牌触发；
/// * [`DriverError::Contract`]：状态机在有输出空间时零进展（机器 bug）。
///
/// # Panics
///
/// 同 [`decode`]：必须在 compio runtime 内轮询。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::{
///     driver::compio as compio_driver,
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
/// #[compio::main]
/// async fn main() {
///     let n = compio_driver::encode::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         compio::io::null(),
///         compio_driver::NonCancellableToken::new(),
///     )
///     .await
///     .expect("编码");
///     assert_eq!(n, 0usize);
/// }
/// ```
#[allow(clippy::manual_async_fn)]
pub fn encode<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: W,
    cancel: C,
) -> impl Future<Output = Result<usize, DriverError<E::Error, std::io::Error>>> + use<'a, T, E, W, C>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + 'a,
    C: TrCancellationToken + 'a,
{
    encode_impl_(encoder, writer, DEFAULT_WINDOW, false, cancel)
}

/// 同 [`encode`]，但用 `window` 指定本地窗口字节数（`0` 按 `1` 处理）。
///
/// # Errors
///
/// 同 [`encode`]。
///
/// # Examples
///
/// ```no_run
/// # use abs_denco::{
/// #     driver::compio as compio_driver,
/// #     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// # };
/// # struct EmptyEncoder;
/// # impl TrEncoder<[u8]> for EmptyEncoder {
/// #     type Error = core::convert::Infallible;
/// #     type Machine<'a> = EmptyMachine where Self: 'a;
/// #     fn machine(&mut self) -> Self::Machine<'_> { EmptyMachine }
/// # }
/// # struct EmptyMachine;
/// # impl TrEncodeMachine for EmptyMachine {
/// #     type Error = core::convert::Infallible;
/// #     fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
/// #         Ok(EncodeMachineStatus::Success { written: 0, sum: 0 })
/// #     }
/// # }
/// #[compio::main]
/// async fn main() {
///     let n = compio_driver::encode_with_window::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         compio::io::null(),
///         1usize,
///         compio_driver::NonCancellableToken::new(),
///     )
///     .await
///     .expect("1 字节窗口编码");
///     assert_eq!(n, 0usize);
/// }
/// ```
#[allow(clippy::manual_async_fn)]
pub fn encode_with_window<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: W,
    window: usize,
    cancel: C,
) -> impl Future<Output = Result<usize, DriverError<E::Error, std::io::Error>>> + use<'a, T, E, W, C>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + 'a,
    C: TrCancellationToken + 'a,
{
    encode_impl_(encoder, writer, window, false, cancel)
}

/// 从 compio 写设备编码一个值、flush 并 **shutdown**（关闭写半部），对端读到 EOF。
///
/// 与 [`encode`] 的唯一差别是收尾多一次 `shutdown`；「一连接一条消息」的协议用
/// 它标记响应结束。编码侧 `T` 锚点写法同 [`encode`]。
///
/// # Errors
///
/// 同 [`encode`]；`shutdown` 失败映射为 [`DriverError::Io`]。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::{
///     driver::compio as compio_driver,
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
/// #[compio::main]
/// async fn main() {
///     compio_driver::encode_close::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         compio::io::null(),
///         compio_driver::NonCancellableToken::new(),
///     )
///     .await
///     .expect("编码并关闭");
/// }
/// ```
#[allow(clippy::manual_async_fn)]
pub fn encode_close<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: W,
    cancel: C,
) -> impl Future<Output = Result<usize, DriverError<E::Error, std::io::Error>>> + use<'a, T, E, W, C>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + 'a,
    C: TrCancellationToken + 'a,
{
    encode_impl_(encoder, writer, DEFAULT_WINDOW, true, cancel)
}

/// 同 [`encode_close`]，但用 `window` 指定本地窗口字节数。
///
/// # Errors
///
/// 同 [`encode_close`]。
///
/// # Examples
///
/// ```no_run
/// # use abs_denco::{
/// #     driver::compio as compio_driver,
/// #     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// # };
/// # struct EmptyEncoder;
/// # impl TrEncoder<[u8]> for EmptyEncoder {
/// #     type Error = core::convert::Infallible;
/// #     type Machine<'a> = EmptyMachine where Self: 'a;
/// #     fn machine(&mut self) -> Self::Machine<'_> { EmptyMachine }
/// # }
/// # struct EmptyMachine;
/// # impl TrEncodeMachine for EmptyMachine {
/// #     type Error = core::convert::Infallible;
/// #     fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
/// #         Ok(EncodeMachineStatus::Success { written: 0, sum: 0 })
/// #     }
/// # }
/// #[compio::main]
/// async fn main() {
///     let n = compio_driver::encode_close_with_window::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         compio::io::null(),
///         1usize,
///         compio_driver::NonCancellableToken::new(),
///     )
///     .await
///     .expect("1 字节窗口编码并关闭");
///     assert_eq!(n, 0usize);
/// }
/// ```
#[allow(clippy::manual_async_fn)]
pub fn encode_close_with_window<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: W,
    window: usize,
    cancel: C,
) -> impl Future<Output = Result<usize, DriverError<E::Error, std::io::Error>>> + use<'a, T, E, W, C>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + 'a,
    C: TrCancellationToken + 'a,
{
    encode_impl_(encoder, writer, window, true, cancel)
}

/// `encode` / `encode_close` 的公共实现：组装可取消 future。
#[allow(clippy::manual_async_fn)]
fn encode_impl_<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: W,
    window: usize,
    close: bool,
    cancel: C,
) -> impl Future<Output = Result<usize, DriverError<E::Error, std::io::Error>>> + use<'a, T, E, W, C>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + 'a,
    C: TrCancellationToken + 'a,
{
    async move {
        EncodeAsync::new(encoder, writer, window, close, PhantomData::<&'a T>)
            .may_cancel_with(cancel)
            .await
    }
}
