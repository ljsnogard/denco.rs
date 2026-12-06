//! tokio 驱动的独立实现（feature = `driver-tokio`）。
//!
//! 本模块**直接**对 [`tokio::io::AsyncRead`] / [`tokio::io::AsyncWrite`] 设备写
//! 驱动循环。公开接口不是返回 `impl Future` 的包装函数，而是直接 re-export
//! [`gen_mcf2::gen_may_cancel_future`] 生成的可取消类型：
//!
//! * [`DecodeAsync`]：`DecodeAsync::new(decoder, reader, &mut window)`；
//! * [`EncodeAsync`]：`EncodeAsync::new(&mut encoder, writer, &mut window)`，写完 `flush`；
//! * [`EncodeCloseAsync`]：同上，写完 `flush` + `shutdown`（对端读到 EOF）。
//!
//! 调用方自行选择取消路径：
//!
//! * `.await`（`IntoFuture` 用 `NonCancellableToken`）：不可取消；
//! * `.may_cancel_with(token).await`（需 `use abs_cancel::TrMayCancel`，或本模块
//!   re-export 的 [`TrMayCancel`]）：可取消（AGENTS #4）。
//!
//! # 窗口缓冲由调用方提供
//!
//! 每个入口都接收 `&mut [u8]` 窗口：驱动自身**不做任何堆分配**，调用方可用栈数组
//! 或复用的长期缓冲。窗口长度决定单次 `read` / `feed` 的上限（`&mut [0u8; 1]`
//! 即 1 字节窗口）；空窗口在「需要进展」时返回
//! [`DriverError::Contract`](super::DriverError::Contract)。
//!
//! # 与 runtime 的关系
//!
//! * 设备按值传入（例如 `UnixStream::into_split()` 的读/写半部），future 拥有设备；
//! * **不 spawn** 任何任务；future 不是 `Send`（内部持有 runtime 设备），因此不能
//!   `tokio::spawn`，单连接顺序处理即可；
//! * 设备的 IO future 需要 tokio reactor 才能推进，所以要在 tokio runtime 内
//!   `.await`（在 runtime 外 poll 会 panic 或永久 pending）。
//!
//! # 取消（AGENTS #4）
//!
//! 公开类型由 `gen_mcf2` 生成（`DecodeAsync` / `EncodeAsync` / `EncodeCloseAsync`
//! 及对应 `Future`）。内部每个设备 await 点用
//! `device_future.ok_or(cancel.child_token().cancellation())`（`abs_cancel` 的
//! [`XtOkOr`]）与令牌竞速，循环头再查 `is_cancelled()` 快速失败；令牌触发时返回
//! [`DriverError::Cancelled`](super::DriverError::Cancelled)，不 panic、不静默挂起。
//! 被取消时 decoder/encoder 随 future 释放，不能续读/续写。
//!
//! # 收尾语义
//!
//! * [`EncodeAsync`]：写完所有字节后 `flush`（数据到达设备），不关闭写半部；
//! * [`EncodeCloseAsync`]：在 flush 基础上 `shutdown`（关闭写半部），对端读到 EOF；
//! * 解码侧读到对端 EOF（`read` 返回 0）时合成
//!   [`DriverError::UnexpectedEof`](super::DriverError::UnexpectedEof)。
//!
//! # 命名提示
//!
//! 模块名与 `tokio` crate 同名，会遮蔽 extern crate 路径；建议别名导入
//! `use abs_denco::driver::tokio as tokio_driver;`（本模块文档与测试均按此写法）。
//!
//! # Examples
//!
//! 在 tokio runtime 内解码一条消息（窗口由调用方栈数组提供）：
//!
//! ```no_run
//! use abs_denco::{
//!     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
//!     driver::tokio::{self as tokio_driver, DecodeAsync},
//! };
//! use tokio::io::duplex;
//!
//! struct DoneDecoder;
//!
//! impl TrDecoder<()> for DoneDecoder {
//!     type Error = core::convert::Infallible;
//!     type Machine<'a>
//!         = DoneMachine
//!     where
//!         Self: 'a;
//!     type Output = ();
//!
//!     fn machine(&mut self) -> Self::Machine<'_> {
//!         DoneMachine
//!     }
//!
//!     fn try_into_output(self) -> Result<(), Self> {
//!         Ok(())
//!     }
//! }
//!
//! struct DoneMachine;
//!
//! impl TrDecodeMachine for DoneMachine {
//!     type Error = core::convert::Infallible;
//!
//!     fn feed(&mut self, _rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
//!         Ok(DecodeMachineStatus::Success { read: 0, sum: 0 })
//!     }
//! }
//!
//! #[tokio::main(flavor = "current_thread")]
//! async fn main() {
//!     let (_tx, rx) = duplex(16usize);
//!     let mut window = [0u8; 8];
//!     // 不可取消路径；可取消路径为 `.may_cancel_with(token).await`。
//!     let () = DecodeAsync::new(DoneDecoder, rx, &mut window)
//!         .await
//!         .expect("零长消息无需输入");
//! }
//! ```

use abs_cancel::{TrCancellationToken, ok_or::XtOkOr};
use gen_mcf2::gen_may_cancel_future;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    de::{TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};

use super::error_::DriverError;

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 读取并解码一条完整消息（`gen_may_cancel_future` 生成公开的 [`DecodeAsync`]）。
#[gen_may_cancel_future(Decode, pub)]
pub(crate) async fn decode_driver_<'a, D, T, R, C>(
    mut decoder: D,
    mut reader: R,
    buf: &'a mut [u8],
    cancel: C,
) -> Result<D::Output, DriverError<D::Error, std::io::Error>>
where
    D: TrDecoder<T> + 'a,
    T: ?Sized + 'a,
    R: AsyncRead + Unpin + 'a,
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
        if buf.is_empty() {
            // 需要读取却没有任何窗口空间：驱动无法推进。
            break Err(DriverError::Contract);
        }
        let res = reader
            .read(&mut buf[filled..])
            .ok_or(cancel.child_token().cancellation())
            .await;
        // `OkOr` 的 Err 负载类型由令牌的 `Cancellation` 决定（通常是 `()`，但
        // `TrCancellationToken` 未约束其 Output），因此不写死类型、只忽略负载。
        let Ok(res) = res else {
            break Err(DriverError::Cancelled);
        };
        let n = res.map_err(DriverError::Io)?;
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
    let res = writer
        .write_all(data)
        .ok_or(cancel.child_token().cancellation())
        .await;
    let Ok(res) = res else {
        return Err(DriverError::Cancelled);
    };
    res.map_err(DriverError::Io)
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
    let res = writer
        .flush()
        .ok_or(cancel.child_token().cancellation())
        .await;
    let Ok(res) = res else {
        return Err(DriverError::Cancelled);
    };
    res.map_err(DriverError::Io)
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
    let res = writer
        .shutdown()
        .ok_or(cancel.child_token().cancellation())
        .await;
    let Ok(res) = res else {
        return Err(DriverError::Cancelled);
    };
    res.map_err(DriverError::Io)
}

/// 编码公共实现：`close = false` 只 flush，`close = true` 再 shutdown。
async fn encode_impl_<'a, T, E, W, C>(
    encoder: &'a mut E,
    mut writer: W,
    buf: &'a mut [u8],
    close: bool,
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + Unpin + 'a,
    C: TrCancellationToken,
{
    let mut machine = encoder.machine();
    loop {
        // 同解码：每个循环头先响应取消（AGENTS #4）。
        if cancel.is_cancelled() {
            return Err(DriverError::Cancelled);
        }
        match machine.feed(buf) {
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

/// 编码一个值并 **flush**（不关闭写半部）。
#[gen_may_cancel_future(Encode, pub)]
pub(crate) async fn encode_driver_<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: W,
    buf: &'a mut [u8],
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + Unpin + 'a,
    C: TrCancellationToken,
{
    encode_impl_(encoder, writer, buf, false, cancel).await
}

/// 编码一个值、flush 并 **shutdown**（对端读到 EOF）。
#[gen_may_cancel_future(EncodeClose, pub)]
pub(crate) async fn encode_close_driver_<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: W,
    buf: &'a mut [u8],
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + Unpin + 'a,
    C: TrCancellationToken,
{
    encode_impl_(encoder, writer, buf, true, cancel).await
}
