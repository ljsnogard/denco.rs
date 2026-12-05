//! tokio 驱动的独立实现（feature = `driver-tokio`）。
//!
//! 本模块**直接**对 [`tokio::io::AsyncRead`] / [`tokio::io::AsyncWrite`] 设备写
//! 驱动循环：内部只有一块本地窗口（[`DEFAULT_WINDOW`] 字节，可经 `*_with_window`
//! 调整），读 → `machine.feed(&input)`，或 `machine.feed(&mut out)` → `write_all`。
//! 不依赖 `abs_buff`、不构造任何环形缓冲适配器，因此启用 `driver-tokio` 不会把
//! `abs_buff` 带进依赖图（feature 真隔离，见 [`crate::driver`] 的 feature 表）。
//!
//! # 与 runtime 的关系
//!
//! * 设备按值传入（例如 `UnixStream::into_split()` 的读/写半部），future 拥有设备；
//! * **不 spawn** 任何任务；future 不是 `Send`（内部持有 runtime 设备与生成类型），
//!   因此不能 `tokio::spawn`，单连接顺序处理即可；
//! * 设备的 IO future 需要 tokio reactor 才能推进，所以要在 tokio runtime 内
//!   `.await`（在 runtime 外 poll 会 panic 或永久 pending）。
//!
//! # 取消（AGENTS #4）
//!
//! 公开入口都接收任意 [`TrCancellationToken`]：公开函数是普通 `fn`、返回
//! `gen_mcf2::gen_may_cancel_future` 生成的可取消 future（生成类型私有）；内部每个
//! 设备 await 点都与令牌的 `cancellation()` 竞速（tokio 原生 future 不实现
//! `TrMayCancel`，见 `driver::cancel_`），循环头再查 `is_cancelled()` 快速失败。
//! 令牌触发时返回 [`DriverError::Cancelled`]，不 panic、不静默挂起。被取消时
//! decoder/encoder 随 future 释放，不能续读/续写。
//!
//! # 收尾语义
//!
//! * [`encode`] 写完所有字节后 `flush`（数据到达设备），**不**关闭写半部；
//! * [`encode_close`] 在 flush 基础上 `shutdown`（关闭写半部），对端读到 EOF；
//! * 解码侧读到对端 EOF（`read` 返回 0）时合成
//!   [`DriverError::UnexpectedEof`]（`sum` 是已消费字节数）。
//!
//! # 命名提示
//!
//! 模块名与 `tokio` crate 同名，会遮蔽 extern crate 路径；建议别名导入
//! `use abs_denco::driver::tokio as tokio_driver;`（本模块文档与测试均按此写法）。

use core::{future::Future, marker::PhantomData};

use abs_cancel::{TrCancellationToken, TrMayCancel};
use gen_mcf2::gen_may_cancel_future;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    de::{TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};

use super::{cancel_::cancel_or_, error_::DriverError};

pub use abs_cancel::{CancelledToken, NonCancellableToken};

/// 默认本地窗口大小（字节）。
///
/// 它只是「每次从设备读 / 每次喂给状态机的最大字节数」，不改变语义；异步设备
/// 通常提供比窗口更细的完成粒度，因此不必把它设得很大。1 字节窗口用于回归
/// 分窗路径（`*_with_window(..., 1)`）。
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
    R: AsyncRead + Unpin,
    C: TrCancellationToken,
{
    let window = window.max(1usize);
    let mut buf = alloc::vec![0u8; window];
    let mut filled = 0usize;
    let mut total = 0usize;
    let mut machine = decoder.machine();
    let outcome = loop {
        // 取消的快速失败路径：即使上一轮设备 future 已完成，也先响应令牌（AGENTS #4）。
        if cancel.is_cancelled() {
            break Err(DriverError::Cancelled);
        }
        let st = machine.status().map_err(DriverError::Machine)?;
        if st.total_consumed().is_some() {
            break Ok(());
        }
        let n = cancel_or_(reader.read(&mut buf[filled..]), &cancel)
            .await
            .map_err(|_| DriverError::Cancelled)?
            .map_err(DriverError::Io)?;
        if n == 0usize {
            // 设备 EOF：消息未完成，`sum` 是状态机已消费的字节数。
            break Err(DriverError::UnexpectedEof { sum: total });
        }
        filled += n;
        let st = machine.feed(&buf[..filled]).map_err(DriverError::Machine)?;
        let read = st.read_count();
        if read > filled {
            break Err(DriverError::Contract);
        }
        total += read;
        if read > 0usize {
            // 未消费的尾巴搬到窗口头部，下一轮继续 append。
            buf.copy_within(read..filled, 0);
            filled -= read;
        }
        if st.total_consumed().is_some() {
            break Ok(());
        }
        // 窗口已满、状态机却一个字节都没消费：窗口无法再增大，只能判定契约破坏。
        if filled == buf.len() && read == 0usize {
            break Err(DriverError::Contract);
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriverError::Contract),
        Err(err) => Err(err),
    }
}

/// 从 tokio 读设备读取并解码**一条完整消息**（默认 [`DEFAULT_WINDOW`] 窗口）。
///
/// `reader` 按值传入（例如 `UnixStream::into_split()` 的读半部）；成功返回 decoder
/// 的输出（可能是 owned 值或借用 decoder arena 的句柄）。成功时不读取下一条消息；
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
/// # Examples
///
/// 在 tokio runtime 内从 `duplex` 读端解码一条零长消息（最小 `DoneDecoder` 只用于
/// 演示入口形状；真实 decoder 来自格式 crate 或 derive 用户入口）：
///
/// ```no_run
/// use abs_denco::{
///     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
///     driver::tokio as tokio_driver,
/// };
/// use tokio::io::duplex;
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
/// #[tokio::main(flavor = "current_thread")]
/// async fn main() {
///     let (_tx, rx) = duplex(16usize);
///     let () = tokio_driver::decode(DoneDecoder, rx, tokio_driver::NonCancellableToken::new())
///         .await
///         .expect("零长消息无需输入");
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
    R: AsyncRead + Unpin + 'a,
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
/// 窗口只影响单次读 / 单次 `feed` 的字节数，不改变解码结果；`1` 是分窗回归路径。
///
/// # Errors
///
/// 同 [`decode`]。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::driver::tokio as tokio_driver;
/// use tokio::io::duplex;
///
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
/// use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};
///
/// #[tokio::main(flavor = "current_thread")]
/// async fn main() {
///     let (_tx, rx) = duplex(16usize);
///     let () = tokio_driver::decode_with_window(
///         DoneDecoder,
///         rx,
///         1usize,
///         tokio_driver::NonCancellableToken::new(),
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
    R: AsyncRead + Unpin + 'a,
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

/// 把一块字节完整写进 tokio 设备（与取消令牌竞速）。
async fn write_all_<TyMachineErr, W, C>(
    writer: &mut W,
    data: &[u8],
    cancel: &C,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite + Unpin,
    C: TrCancellationToken + ?Sized,
{
    cancel_or_(writer.write_all(data), cancel)
        .await
        .map_err(|_| DriverError::Cancelled)?
        .map_err(DriverError::Io)
}

/// flush tokio 设备（与取消令牌竞速）。
async fn flush_<TyMachineErr, W, C>(
    writer: &mut W,
    cancel: &C,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite + Unpin,
    C: TrCancellationToken + ?Sized,
{
    cancel_or_(writer.flush(), cancel)
        .await
        .map_err(|_| DriverError::Cancelled)?
        .map_err(DriverError::Io)
}

/// shutdown tokio 设备写半部（与取消令牌竞速）。
async fn shutdown_<TyMachineErr, W, C>(
    writer: &mut W,
    cancel: &C,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite + Unpin,
    C: TrCancellationToken + ?Sized,
{
    cancel_or_(writer.shutdown(), cancel)
        .await
        .map_err(|_| DriverError::Cancelled)?
        .map_err(DriverError::Io)
}

/// 编码一个值并写进 tokio 设备（取消安全实现，`gen_may_cancel_future` 生成类型）。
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
    W: AsyncWrite + Unpin + 'a,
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
                write_all_(&mut writer, &buf[..written], &cancel).await?;
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
                if written > buf.len() {
                    return Err(DriverError::Contract);
                }
                write_all_(&mut writer, &buf[..written], &cancel).await?;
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
                    write_all_(&mut writer, &buf[..written], &cancel).await?;
                }
                return Err(DriverError::Machine(err));
            }
        }
    }
}

/// 从 tokio 写设备编码一个值并 **flush**（不关闭写半部），返回累计字节数。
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
/// # Examples
///
/// ```no_run
/// use abs_denco::{
///     driver::tokio as tokio_driver,
///     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// };
/// use tokio::io::duplex;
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
/// #[tokio::main(flavor = "current_thread")]
/// async fn main() {
///     let (tx, _rx) = duplex(16usize);
///     let n = tokio_driver::encode::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         tx,
///         tokio_driver::NonCancellableToken::new(),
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
    W: AsyncWrite + Unpin + 'a,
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
/// #     driver::tokio as tokio_driver,
/// #     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// # };
/// # use tokio::io::duplex;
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
/// #[tokio::main(flavor = "current_thread")]
/// async fn main() {
///     let (tx, _rx) = duplex(16usize);
///     let n = tokio_driver::encode_with_window::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         tx,
///         1usize,
///         tokio_driver::NonCancellableToken::new(),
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
    W: AsyncWrite + Unpin + 'a,
    C: TrCancellationToken + 'a,
{
    encode_impl_(encoder, writer, window, false, cancel)
}

/// 从 tokio 写设备编码一个值、flush 并 **shutdown**（关闭写半部），对端读到 EOF。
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
///     driver::tokio as tokio_driver,
///     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// };
/// use tokio::io::duplex;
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
/// #[tokio::main(flavor = "current_thread")]
/// async fn main() {
///     let (tx, _rx) = duplex(16usize);
///     tokio_driver::encode_close::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         tx,
///         tokio_driver::NonCancellableToken::new(),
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
    W: AsyncWrite + Unpin + 'a,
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
/// #     driver::tokio as tokio_driver,
/// #     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// # };
/// # use tokio::io::duplex;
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
/// #[tokio::main(flavor = "current_thread")]
/// async fn main() {
///     let (tx, _rx) = duplex(16usize);
///     let n = tokio_driver::encode_close_with_window::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         tx,
///         1usize,
///         tokio_driver::NonCancellableToken::new(),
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
    W: AsyncWrite + Unpin + 'a,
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
    W: AsyncWrite + Unpin + 'a,
    C: TrCancellationToken + 'a,
{
    async move {
        EncodeAsync::new(encoder, writer, window, close, PhantomData::<&'a T>)
            .may_cancel_with(cancel)
            .await
    }
}
