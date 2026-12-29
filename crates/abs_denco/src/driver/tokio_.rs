//! tokio 驱动的独立实现（feature = `driver-tokio`）。
//!
//! 本模块**直接**对 [`tokio::io::AsyncRead`] / [`tokio::io::AsyncWrite`] 设备写
//! 驱动循环：读 → `machine.feed(&input)`，或 `machine.feed(&mut window)` →
//! `write_all`。不依赖 `abs_buff`、不构造任何环形缓冲适配器，因此启用
//! `driver-tokio` 不会把 `abs_buff` 带进依赖图（feature 真隔离，见
//! [`crate::driver`] 的 feature 表）。
//!
//! # 形状：设备侧扩展 trait + 普通 `async fn`
//!
//! * [`XtReadDecode::decode_async`]：读取并解码一条完整消息；
//! * [`XtWriteEncode::encode_async`]：编码并写出，随后 `flush`；
//! * [`XtWriteEncode::encode_close_async`]：编码并写出，`flush` 后 `shutdown`，
//!   让对端读到 EOF。
//!
//! 三个入口都是**普通 `async fn`**：不依赖 `gen_mcf2`，也不接收取消令牌，
//! 因此 **stable 工具链即可使用**。取消由调用方通过 drop future 决定
//! （例如 `tokio::select!` / `tokio::time::timeout` 包一层）；需要逐 await 点
//! 响应令牌时，使用 `driver::buffex` 的 `.may_cancel_with(token)` 路径。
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
//! * 设备按 `&mut` 借用（例如 `UnixStream::into_split()` 的读/写半部交给调用方
//!   持有后按需借用）；**不 spawn** 任何任务；
//! * future 不是 `Send`（内部持有 decoder/encoder 的状态机），单连接顺序处理即可；
//! * 设备的 IO future 需要 tokio reactor 才能推进，所以要在 tokio runtime 内
//!   `.await`（在 runtime 外 poll 会 panic 或永久 pending）。
//!
//! # 收尾
//!
//! `encode_async` 只 `flush`；`encode_close_async` 额外 `shutdown` 写半部。
//!
//! # 命名提示
//!
//! 模块名与 `tokio` crate 同名，会遮蔽 extern crate 路径；建议别名导入
//! `use abs_denco::driver::tokio as tokio_driver;`（本模块文档与测试均按此写法）。

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::error_::DriverError;
use crate::{
    de::{TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 为所有 tokio `AsyncRead + Unpin` 设备提供的解码扩展。
///
/// # Examples
///
/// 在 tokio runtime 内从 `duplex` 读端解码一条零长消息（最小 `DoneDecoder` 只用于
/// 演示入口形状；真实 decoder 来自格式 crate 或 derive 用户入口）：
///
/// ```no_run
/// use abs_denco::{
///     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
///     driver::tokio::XtReadDecode,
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
///     let (_tx, mut rx) = duplex(16usize);
///     let mut window = [0u8; 8];
///     let () = rx
///         .decode_async(DoneDecoder, &mut window)
///         .await
///         .expect("零长消息无需输入");
/// }
/// ```
#[allow(async_fn_in_trait)]
pub trait XtReadDecode: AsyncRead + Unpin + Sized {
    /// 读取并解码一条完整消息。
    ///
    /// # Errors
    ///
    /// * [`DriverError::Machine`]：格式/状态机错误（带偏移）；
    /// * [`DriverError::Io`]：设备读错误；
    /// * [`DriverError::UnexpectedEof`]：消息完成前对端关闭（`sum` 为已消费字节数）；
    /// * [`DriverError::Contract`]：驱动与状态机契约被破坏（机器 bug 或空窗口）。
    async fn decode_async<'f, D, T>(
        &'f mut self,
        decoder: D,
        window: &'f mut [u8],
    ) -> Result<D::Output, DriverError<D::Error, std::io::Error>>
    where
        D: 'f + TrDecoder<T>,
        T: 'f + ?Sized,
    {
        tokio_read_decode_async_(self, decoder, window).await
    }
}

impl<R> XtReadDecode for R where R: AsyncRead + Unpin + Sized {}

/// 读取并解码一条完整消息（普通 `async fn`；feature 见模块文档）。
async fn tokio_read_decode_async_<'a, R, D, T>(
    reader: &'a mut R,
    mut decoder: D,
    window: &'a mut [u8],
) -> Result<D::Output, DriverError<D::Error, std::io::Error>>
where
    R: 'a + AsyncRead + Unpin,
    D: 'a + TrDecoder<T>,
    T: 'a + ?Sized,
{
    let mut filled = 0usize;
    let mut total = 0usize;
    let mut machine = decoder.machine();
    let outcome = loop {
        let st = machine.status().map_err(DriverError::Machine)?;
        if st.total_consumed().is_some() {
            break Ok(());
        }
        if window.is_empty() {
            // 空窗口无法再提供输入；`read` 空切片会返回 0，继续会被误判成 EOF。
            break Err(DriverError::Contract);
        }
        let n = read_(reader, &mut window[filled..]).await?;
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

/// 从 tokio 读设备读取一次。
async fn read_<TyMachineErr, R>(
    reader: &mut R,
    buf: &mut [u8],
) -> Result<usize, DriverError<TyMachineErr, std::io::Error>>
where
    R: AsyncRead + Unpin,
{
    reader.read(buf).await.map_err(DriverError::Io)
}

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 为所有 tokio `AsyncWrite + Unpin` 设备提供的编码扩展。
///
/// `encode_async` 写完 `flush`；`encode_close_async` 额外 `shutdown` 写半部。
///
/// # Examples
///
/// 在 tokio runtime 内编码一个零长值并关闭写半部：
///
/// ```no_run
/// use abs_denco::{
///     driver::tokio::XtWriteEncode,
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
/// #[tokio::main(flavor = "current_thread")]
/// async fn main() {
///     let (mut tx, _rx) = duplex(16usize);
///     let mut window = [0u8; 8];
///     let n = tx
///         .encode_close_async::<_, [u8]>(&mut EmptyEncoder, &mut window)
///         .await
///         .expect("编码并关闭");
///     assert_eq!(n, 0usize);
/// }
/// ```
#[allow(async_fn_in_trait)]
pub trait XtWriteEncode: AsyncWrite + Unpin + Sized {
    /// 编码一个值并写进设备，随后 `flush`，返回累计字节数。
    ///
    /// # Errors
    ///
    /// * [`DriverError::Machine`]：格式/状态机错误（`err.written()` 之前的前缀已写出）；
    /// * [`DriverError::Io`]：设备写 / flush 错误；
    /// * [`DriverError::Contract`]：状态机在有输出空间时零进展（机器 bug）。
    async fn encode_async<'f, E, T>(
        &'f mut self,
        encoder: &'f mut E,
        window: &'f mut [u8],
    ) -> Result<usize, DriverError<E::Error, std::io::Error>>
    where
        E: 'f + TrEncoder<T>,
        T: 'f + ?Sized,
    {
        encode_impl_(self, encoder, window, false).await
    }

    /// 同 [`Self::encode_async`]，但在 `flush` 后 `shutdown` 写半部，让对端读到 EOF。
    ///
    /// # Errors
    ///
    /// 同 [`Self::encode_async`]；`shutdown` 失败映射为 [`DriverError::Io`]。
    async fn encode_close_async<'f, E, T>(
        &'f mut self,
        encoder: &'f mut E,
        window: &'f mut [u8],
    ) -> Result<usize, DriverError<E::Error, std::io::Error>>
    where
        E: 'f + TrEncoder<T>,
        T: 'f + ?Sized,
    {
        encode_impl_(self, encoder, window, true).await
    }
}

impl<W> XtWriteEncode for W where W: AsyncWrite + Unpin + Sized {}

/// `encode_async` / `encode_close_async` 的公共实现。
async fn encode_impl_<'a, W, E, T>(
    writer: &'a mut W,
    encoder: &'a mut E,
    window: &'a mut [u8],
    close: bool,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    W: 'a + AsyncWrite + Unpin,
    E: 'a + TrEncoder<T>,
    T: 'a + ?Sized,
{
    let mut machine = encoder.machine();
    loop {
        match machine.feed(window) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                if written == 0usize || written > window.len() {
                    return Err(DriverError::Contract);
                }
                write_all_(writer, &window[..written]).await?;
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
                if written > window.len() {
                    return Err(DriverError::Contract);
                }
                write_all_(writer, &window[..written]).await?;
                flush_(writer).await?;
                if close {
                    shutdown_(writer).await?;
                }
                return Ok(sum);
            }
            Err(err) => {
                // 错误也可能是「写了一半才发现」：有效前缀仍需交给设备。
                let written = err.written();
                if written > 0usize && written <= window.len() {
                    write_all_(writer, &window[..written]).await?;
                }
                return Err(DriverError::Machine(err));
            }
        }
    }
}

/// 把一块字节完整写进 tokio 设备。
async fn write_all_<TyMachineErr, W>(
    writer: &mut W,
    data: &[u8],
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(data).await.map_err(DriverError::Io)
}

/// flush tokio 设备。
async fn flush_<TyMachineErr, W>(
    writer: &mut W,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite + Unpin,
{
    writer.flush().await.map_err(DriverError::Io)
}

/// shutdown tokio 设备写半部。
async fn shutdown_<TyMachineErr, W>(
    writer: &mut W,
) -> Result<(), DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite + Unpin,
{
    writer.shutdown().await.map_err(DriverError::Io)
}
