//! smol / futures-lite 驱动的独立实现（feature = `driver-smol`）。
//!
//! smol 自己不做 IO：`smol::io` 就是 [`futures_lite::io`] 的重导出，`async-net` /
//! `async-io` 的设备实现的也是这一族 trait。因此本模块**直接**对
//! [`futures_lite::io::AsyncRead`] / [`futures_lite::io::AsyncWrite`] 设备写驱动
//! 循环：读 → `machine.feed(&input)`，或 `machine.feed(&mut window)` →
//! `write_all`。不依赖 `abs_buff`、不构造任何环形缓冲适配器，也不依赖 `smol`
//! 本体（用户可用 `smol::block_on`、`LocalExecutor` 或任意执行器轮询）。
//!
//! # 形状：设备侧扩展 trait + 命名 `*Async`
//!
//! * [`XtReadDecode::decode_async`] → [`SmolReadDecodeAsync`]；
//! * [`XtWriteEncode::encode_async`] → [`SmolWriteEncodeAsync`]（写完 `flush`）；
//! * [`XtWriteEncode::encode_close_async`] → [`SmolWriteEncodeCloseAsync`]
//!   （写完 `flush` + `close`，对端读到 EOF）。
//!
//! 方法签名里**没有取消令牌**：返回的 `*Async` 实现了
//! [`TrMayCancel`](abs_cancel::TrMayCancel)，由调用方选择路径——
//! `.await` 不可取消，`.may_cancel_with(token).await` 可取消（AGENTS #4）。
//!
//! # 窗口缓冲由调用方提供
//!
//! 每个入口都接收 `&mut [u8]` 窗口：驱动自身**不做任何堆分配**，调用方可用栈
//! 数组或复用的长期缓冲。窗口长度决定单次 `read` / `feed` 的上限
//! （`&mut [0u8; 1]` 即 1 字节窗口）；空窗口在「需要进展」时返回
//! [`DriverError::Contract`](super::DriverError::Contract)。
//!
//! # 与 runtime 的关系
//!
//! * 设备按 `&mut` 借用（`async_net::unix::UnixStream` 等设备可直接传入）；
//!   **不 spawn** 任何任务；
//! * future 不是 `Send`（内部持有生成类型），单连接顺序处理即可；
//! * 设备 IO future 由当前执行器轮询即可（`smol::block_on`、`LocalExecutor`、
//!   `async_io` 或任何自定义执行体）。
//!
//! # 取消与收尾
//!
//! 内部每个设备 await 点用
//! `device_future.ok_or(cancel.child_token().cancellation())`（`abs_cancel` 的
//! [`XtOkOr`]）与令牌竞速，循环头再查 `is_cancelled()` 快速失败；令牌触发时返回
//! [`DriverError::Cancelled`](super::DriverError::Cancelled)，不 panic、不静默挂起。
//! 被取消时 decoder/encoder 随 future 释放，不能续读/续写。
//!
//! 写侧收尾：`encode_async` 只 `flush`；`encode_close_async` 额外 `close`。
//!
//! # 命名提示
//!
//! 模块名与 `smol` crate 同名，会遮蔽 extern crate 路径；建议别名导入
//! `use abs_denco::driver::smol as smol_driver;`。

use futures_lite::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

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

/// 为所有 `futures_lite::io::AsyncRead + Unpin` 设备提供的解码扩展。
///
/// # Examples
///
/// 在任意执行器（这里用 `futures_lite::future::block_on`）上从内存设备解码一条
/// 零长消息（最小 `DoneDecoder` 只用于演示入口形状；真实 decoder 来自格式 crate
/// 或 derive 用户入口）：
///
/// ```no_run
/// use abs_denco::{
///     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
///     driver::smol::XtReadDecode,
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
/// futures_lite::future::block_on(async {
///     let mut reader = futures_lite::io::Cursor::new(&b""[..]);
///     let mut window = [0u8; 8];
///     // 可取消路径：`.may_cancel_with(token).await`（需 `TrMayCancel` 在作用域内）。
///     let () = reader
///         .decode_async(DoneDecoder, &mut window)
///         .await
///         .expect("零长消息无需输入");
/// });
/// ```
pub trait XtReadDecode: AsyncRead + Unpin + Sized {
    /// 读取并解码一条完整消息，返回命名的可取消任务。
    ///
    /// # Errors
    ///
    /// 返回的 future 以 [`DriverError`](super::DriverError) 报告失败：
    /// * [`DriverError::Machine`]：格式/状态机错误（带偏移）；
    /// * [`DriverError::Io`]：设备读错误；
    /// * [`DriverError::Cancelled`]：取消令牌触发；
    /// * [`DriverError::UnexpectedEof`]：消息完成前对端关闭（`sum` 为已消费字节数）；
    /// * [`DriverError::Contract`]：驱动与状态机契约被破坏（机器 bug 或空窗口）。
    fn decode_async<'f, D, T>(
        &'f mut self,
        decoder: D,
        window: &'f mut [u8],
    ) -> SmolReadDecodeAsync<'f, 'f, Self, D, T>
    where
        D: 'f + TrDecoder<T>,
        T: 'f + ?Sized,
    {
        SmolReadDecodeAsync::new(self, decoder, window)
    }
}

impl<R> XtReadDecode for R where R: AsyncRead + Unpin + Sized {}

/// 读取并解码一条完整消息（`gen_may_cancel_future` 生成公开的
/// [`SmolReadDecodeAsync`]）。
#[gen_may_cancel_future(SmolReadDecode, pub, new(pub(crate)))]
async fn smol_read_decode_async_<'a, R, D, T, C>(
    reader: &'a mut R,
    mut decoder: D,
    window: &'a mut [u8],
    cancel: C,
) -> Result<D::Output, DriverError<D::Error, std::io::Error>>
where
    R: 'a + AsyncRead + Unpin,
    D: 'a + TrDecoder<T>,
    T: 'a + ?Sized,
    C: TrCancellationToken,
{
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
        if window.is_empty() {
            // 空窗口无法再提供输入；`read` 空切片会返回 0，继续会被误判为 EOF。
            break Err(DriverError::Contract);
        }
        let n = read_(reader, &mut window[filled..], &cancel).await?;
        if n == 0usize {
            // 设备 EOF：消息未完成，`sum` 是状态机已消费的字节数。
            break Err(DriverError::UnexpectedEof { sum: total });
        }
        filled += n;
        let st = machine
            .feed(&window[..filled])
            .map_err(DriverError::Machine)?;
        let read = st.read_count();
        if read > filled {
            break Err(DriverError::Contract);
        }
        total += read;
        if read > 0usize {
            // 未消费的尾巴搬到窗口头部，下一轮继续 append。
            window.copy_within(read..filled, 0);
            filled -= read;
        }
        if st.total_consumed().is_some() {
            break Ok(());
        }
        // 窗口已满、状态机却一个字节都没消费：窗口无法再增大，只能判定契约破坏。
        if filled == window.len() && read == 0usize {
            break Err(DriverError::Contract);
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriverError::Contract),
        Err(err) => Err(err),
    }
}

/// 从 smol 读设备读取一次，并与取消令牌竞速。
async fn read_<TyMachineErr, R, C>(
    reader: &mut R,
    buf: &mut [u8],
    cancel: &C,
) -> Result<usize, DriverError<TyMachineErr, std::io::Error>>
where
    R: AsyncRead + Unpin,
    C: TrCancellationToken + ?Sized,
{
    match reader
        .read(buf)
        .ok_or(cancel.child_token().cancellation())
        .await
    {
        Ok(Ok(n)) => Ok(n),
        Ok(Err(err)) => Err(DriverError::Io(err)),
        Err(_) => Err(DriverError::Cancelled),
    }
}

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 为所有 `futures_lite::io::AsyncWrite + Unpin` 设备提供的编码扩展。
///
/// `encode_async` 写完 `flush`；`encode_close_async` 额外 `close` 写半部。
///
/// # Examples
///
/// 在任意执行器上编码一个零长值并关闭写半部：
///
/// ```no_run
/// use abs_denco::{
///     driver::smol::XtWriteEncode,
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
/// futures_lite::future::block_on(async {
///     let mut writer = futures_lite::io::Cursor::new(Vec::<u8>::new());
///     let mut window = [0u8; 8];
///     let n = writer
///         .encode_close_async::<_, [u8]>(&mut EmptyEncoder, &mut window)
///         .await
///         .expect("编码并关闭");
///     assert_eq!(n, 0usize);
/// });
/// ```
pub trait XtWriteEncode: AsyncWrite + Unpin + Sized {
    /// 编码一个值并写进设备，随后 `flush`，返回累计字节数。
    ///
    /// # Errors
    ///
    /// * [`DriverError::Machine`]：格式/状态机错误（`err.written()` 之前的前缀已写出）；
    /// * [`DriverError::Io`]：设备写 / flush 错误；
    /// * [`DriverError::Cancelled`]：取消令牌触发；
    /// * [`DriverError::Contract`]：状态机在有输出空间时零进展（机器 bug）。
    fn encode_async<'f, E, T>(
        &'f mut self,
        encoder: &'f mut E,
        window: &'f mut [u8],
    ) -> SmolWriteEncodeAsync<'f, 'f, Self, E, T>
    where
        E: 'f + TrEncoder<T>,
        T: 'f + ?Sized,
    {
        SmolWriteEncodeAsync::new(self, encoder, window)
    }

    /// 同 [`Self::encode_async`]，但在 `flush` 后 `close` 写半部，让对端读到 EOF。
    ///
    /// # Errors
    ///
    /// 同 [`Self::encode_async`]；`close` 失败映射为 [`DriverError::Io`]。
    fn encode_close_async<'f, E, T>(
        &'f mut self,
        encoder: &'f mut E,
        window: &'f mut [u8],
    ) -> SmolWriteEncodeCloseAsync<'f, 'f, Self, E, T>
    where
        E: 'f + TrEncoder<T>,
        T: 'f + ?Sized,
    {
        SmolWriteEncodeCloseAsync::new(self, encoder, window)
    }
}

impl<W> XtWriteEncode for W where W: AsyncWrite + Unpin + Sized {}

/// 编码一个值并写进 smol 设备后 `flush`（`gen_may_cancel_future` 生成公开的
/// [`SmolWriteEncodeAsync`]）。
#[gen_may_cancel_future(SmolWriteEncode, pub, new(pub(crate)))]
async fn smol_write_encode_async_<'a, W, E, T, C>(
    writer: &'a mut W,
    encoder: &'a mut E,
    window: &'a mut [u8],
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    W: 'a + AsyncWrite + Unpin,
    E: 'a + TrEncoder<T>,
    T: 'a + ?Sized,
    C: TrCancellationToken,
{
    encode_impl_(writer, encoder, window, false, cancel).await
}

/// 编码一个值并写进 smol 设备后 `flush` + `close`
/// （`gen_may_cancel_future` 生成公开的 [`SmolWriteEncodeCloseAsync`]）。
#[gen_may_cancel_future(SmolWriteEncodeClose, pub, new(pub(crate)))]
async fn smol_write_encode_close_async_<'a, W, E, T, C>(
    writer: &'a mut W,
    encoder: &'a mut E,
    window: &'a mut [u8],
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    W: 'a + AsyncWrite + Unpin,
    E: 'a + TrEncoder<T>,
    T: 'a + ?Sized,
    C: TrCancellationToken,
{
    encode_impl_(writer, encoder, window, true, cancel).await
}

/// `encode_async` / `encode_close_async` 的公共实现。
async fn encode_impl_<'a, W, E, T, C>(
    writer: &'a mut W,
    encoder: &'a mut E,
    window: &'a mut [u8],
    close: bool,
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    W: 'a + AsyncWrite + Unpin,
    E: 'a + TrEncoder<T>,
    T: 'a + ?Sized,
    C: TrCancellationToken,
{
    let mut machine = encoder.machine();
    loop {
        // 同解码：每个循环头先响应取消（AGENTS #4）。
        if cancel.is_cancelled() {
            return Err(DriverError::Cancelled);
        }
        match machine.feed(window) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                if written == 0usize || written > window.len() {
                    return Err(DriverError::Contract);
                }
                write_all_(writer, &window[..written], &cancel).await?;
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
                if written > window.len() {
                    return Err(DriverError::Contract);
                }
                write_all_(writer, &window[..written], &cancel).await?;
                flush_(writer, &cancel).await?;
                if close {
                    close_(writer, &cancel).await?;
                }
                return Ok(sum);
            }
            Err(err) => {
                // 错误也可能是「写了一半才发现」：有效前缀仍需交给设备。
                let written = err.written();
                if written > 0usize && written <= window.len() {
                    write_all_(writer, &window[..written], &cancel).await?;
                }
                return Err(DriverError::Machine(err));
            }
        }
    }
}

/// 把一块字节完整写进 smol 设备（与取消令牌竞速）。
async fn write_all_<TyMachineErr, W, C>(
    writer: &mut W,
    data: &[u8],
    cancel: &C,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite + Unpin,
    C: TrCancellationToken + ?Sized,
{
    match writer
        .write_all(data)
        .ok_or(cancel.child_token().cancellation())
        .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(DriverError::Io(err)),
        Err(_) => Err(DriverError::Cancelled),
    }
}

/// flush smol 设备（与取消令牌竞速）。
async fn flush_<TyMachineErr, W, C>(
    writer: &mut W,
    cancel: &C,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite + Unpin,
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

/// close smol 设备写半部（与取消令牌竞速）。
async fn close_<TyMachineErr, W, C>(
    writer: &mut W,
    cancel: &C,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite + Unpin,
    C: TrCancellationToken + ?Sized,
{
    match writer
        .close()
        .ok_or(cancel.child_token().cancellation())
        .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(DriverError::Io(err)),
        Err(_) => Err(DriverError::Cancelled),
    }
}
