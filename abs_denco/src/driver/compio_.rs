//! compio 驱动的独立实现（feature = `driver-compio`）。
//!
//! 本模块**直接**对 [`compio::io::AsyncRead`] / [`compio::io::AsyncWrite`] 设备写
//! 驱动循环。公开接口不是返回 `impl Future` 的包装函数，而是直接 re-export
//! [`gen_mcf2::gen_may_cancel_future`] 生成的可取消类型：
//!
//! * [`DecodeAsync`]：`DecodeAsync::new(decoder, reader, window_buf)`；
//! * [`EncodeAsync`]：`EncodeAsync::new(&mut encoder, writer, window_buf)`，写完 `flush`；
//! * [`EncodeCloseAsync`]：同上，写完 `flush` + `shutdown`（对端读到 EOF）。
//!
//! 调用方自行选择取消路径：
//!
//! * `.await`（`IntoFuture` 用 `NonCancellableToken`）：不可取消；
//! * `.may_cancel_with(token).await`（需 [`TrMayCancel`](abs_cancel::TrMayCancel)）：
//!   可取消（AGENTS #4）。
//!
//! # 窗口缓冲由调用方提供（完成式 IO 的所有权要求）
//!
//! compio 的读写是**完成式**：缓冲区所有权随操作交给 runtime，完成后随
//! `BufResult` 归还。因此窗口缓冲只能**按值**传入，且必须实现
//! [`compio::buf::IoBufMut`]——例如 `[u8; N]`、`Vec<u8>`、`Box<[u8]>`。
//! 驱动自身不做堆分配（解码侧仅在「状态机一次消费不完读入数据」的罕见路径上把
//! 未消费的尾巴复制到内部 carry 缓冲，正常路径零额外拷贝）。缓冲被 future 消费，
//! 取消/出错时随 future 一起释放。
//!
//! 窗口缓冲长度决定单次 `read` / `feed` 的上限；空缓冲在「需要进展」时返回
//! [`DriverError::Contract`](super::DriverError::Contract)。
//!
//! # 与 compio 完成式 IO 的关系
//!
//! * **必须在运行中的 compio runtime 内 `.await`**（完成式操作需要 runtime 的
//!   proactor；runtime 外轮询会 panic/挂起）；
//! * **不 spawn** 任何任务（不做后台泵）：驱动 future 自己就是全部状态机；
//!   future 不是 `Send`、绑定本线程 runtime；
//! * 设备不再要求 `'static`：future 直接按值持有设备，没有后台任务借用它。
//!
//! # 取消（AGENTS #4）
//!
//! 公开类型由 `gen_mcf2` 生成。内部每个设备 await 点用
//! `device_future.ok_or(cancel.child_token().cancellation())`（`abs_cancel` 的
//! `XtOkOr`）与令牌竞速，循环头再查 `is_cancelled()` 快速失败；令牌触发时返回
//! [`DriverError::Cancelled`](super::DriverError::Cancelled)，不 panic、不静默挂起。
//! 竞速失败时丢弃的完成式 future 会向 runtime 发起取消：缓冲区由 runtime 持有到
//! 操作真正结束，因此不会出现「缓冲区已释放、内核仍在写」的悬垂。
//!
//! # 命名提示
//!
//! 模块名与 `compio` crate 同名，会遮蔽 extern crate 路径；建议别名导入
//! `use abs_denco::driver::compio as compio_driver;`（本模块文档与测试均按此写法）。
//!
//! # Examples
//!
//! 在 compio runtime 内解码一条消息（窗口由调用方提供）：
//!
//! ```no_run
//! use abs_denco::{
//!     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
//!     driver::compio::DecodeAsync,
//! };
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
//! #[compio::main]
//! async fn main() {
//!     // 不可取消路径；可取消路径为 `.may_cancel_with(token).await`。
//!     let () = DecodeAsync::new(DoneDecoder, compio::io::null(), [0u8; 8])
//!         .await
//!         .expect("零长消息无需输入");
//! }
//! ```

use abs_cancel::{TrCancellationToken, ok_or::XtOkOr};
use compio::{
    buf::{BufResult, IntoInner, IoBufMut},
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
};
use gen_mcf2::gen_may_cancel_future;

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
pub(crate) async fn decode_driver_<'a, D, T, R, B, C>(
    mut decoder: D,
    mut reader: R,
    mut buf: B,
    cancel: C,
) -> Result<D::Output, DriverError<D::Error, std::io::Error>>
where
    D: TrDecoder<T> + 'a,
    T: ?Sized + 'a,
    R: AsyncRead + 'a,
    B: IoBufMut,
    C: TrCancellationToken,
{
    let mut machine = decoder.machine();
    let mut total = 0usize;
    // 只有「状态机一次消费不完读入数据」时才会用到的尾巴缓冲；正常路径为空、不分配。
    let mut carry: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let outcome = 'drive: loop {
        // 取消的快速失败路径：即使上一轮设备 future 已完成，也先响应令牌（AGENTS #4）。
        if cancel.is_cancelled() {
            break Err(DriverError::Cancelled);
        }
        let st = machine.status().map_err(DriverError::Machine)?;
        if st.total_consumed().is_some() {
            break Ok(());
        }
        // 上一轮残留的输入尾巴先喂给状态机（顺序在本次新数据之前）。
        if !carry.is_empty() {
            let mut consumed_any = false;
            loop {
                let st = machine.feed(&carry).map_err(DriverError::Machine)?;
                let read = st.read_count();
                if read > carry.len() {
                    break 'drive Err(DriverError::Contract);
                }
                total += read;
                if read > 0usize {
                    carry.drain(..read);
                    consumed_any = true;
                }
                if st.total_consumed().is_some() {
                    break 'drive Ok(());
                }
                if read == 0usize || carry.is_empty() {
                    break;
                }
            }
            if !carry.is_empty() {
                // 状态机在 carry 上零进展、需要更多输入：把新数据拼到 carry 尾部。
                // 这是本实现唯一会额外拷贝输入的路径（且只拷贝新读到的这一段）。
                let cap = buf.buf_capacity();
                if cap == 0usize {
                    break Err(DriverError::Contract);
                }
                let res = reader
                    .read(buf)
                    .ok_or(cancel.child_token().cancellation())
                    .await;
                let Ok(BufResult(res, next_buf)) = res else {
                    break Err(DriverError::Cancelled);
                };
                buf = next_buf;
                let n = res.map_err(DriverError::Io)?;
                if n == 0usize {
                    break Err(DriverError::UnexpectedEof { sum: total });
                }
                // 注意：compio 的 `read` 只保证「读入多少由返回值 n 给出」，缓冲的
                // `as_init()` 长度不一定是 n（例如 `Vec` 可能保留原有长度），因此
                // 必须显式按 `n` 截取本次有效字节。
                let data = &buf.as_init()[..n];
                carry.extend_from_slice(data);
                // 满窗口仍零进展：状态机 / 驱动契约被破坏，避免 carry 无限增长。
                if !consumed_any && n == cap {
                    break Err(DriverError::Contract);
                }
                continue 'drive;
            }
        }
        // carry 已空：读新数据并直接喂给状态机。
        let cap = buf.buf_capacity();
        if cap == 0usize {
            break Err(DriverError::Contract);
        }
        let res = reader
            .read(buf)
            .ok_or(cancel.child_token().cancellation())
            .await;
        let Ok(BufResult(res, next_buf)) = res else {
            break Err(DriverError::Cancelled);
        };
        buf = next_buf;
        let n = res.map_err(DriverError::Io)?;
        if n == 0usize {
            break Err(DriverError::UnexpectedEof { sum: total });
        }
        // 同 carry 分支：按返回值 n 截取本次有效字节（`as_init()` 长度不一定等于 n）。
        let data = &buf.as_init()[..n];
        let mut pos = 0usize;
        loop {
            let st = machine.feed(&data[pos..]).map_err(DriverError::Machine)?;
            let read = st.read_count();
            if read > data.len() - pos {
                break 'drive Err(DriverError::Contract);
            }
            total += read;
            pos += read;
            if st.total_consumed().is_some() {
                break 'drive Ok(());
            }
            if pos == data.len() {
                break;
            }
            if read == 0usize {
                // 状态机需要更多输入：剩余字节留到下一轮（连同后续新数据一起喂）。
                // 满窗口仍零消费属于契约破坏（与同步驱动判据一致）。
                if pos == 0usize && n == cap {
                    break 'drive Err(DriverError::Contract);
                }
                carry.extend_from_slice(&data[pos..]);
                break;
            }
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

/// 把窗口前 `written` 个字节完整写进 compio 设备（与取消令牌竞速），并归还缓冲。
///
/// 完成式 `write_all` 取走缓冲区所有权、完成后经 `BufResult` 归还；窗口缓冲在
/// 成功路径上原样返回，驱动无需重新分配。
async fn write_all_<TyMachineErr, W, B, C>(
    writer: &mut W,
    buf: B,
    written: usize,
    cancel: &C,
) -> Result<B, DriverError<TyMachineErr, std::io::Error>>
where
    W: AsyncWrite,
    B: IoBufMut,
    C: TrCancellationToken + ?Sized,
{
    let res = writer
        .write_all(buf.slice(..written))
        .ok_or(cancel.child_token().cancellation())
        .await;
    let Ok(BufResult(res, part)) = res else {
        return Err(DriverError::Cancelled);
    };
    let buf = part.into_inner();
    res.map_err(DriverError::Io)?;
    Ok(buf)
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
    let res = writer
        .flush()
        .ok_or(cancel.child_token().cancellation())
        .await;
    let Ok(res) = res else {
        return Err(DriverError::Cancelled);
    };
    res.map_err(DriverError::Io)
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
async fn encode_impl_<'a, T, E, W, B, C>(
    encoder: &'a mut E,
    mut writer: W,
    mut buf: B,
    close: bool,
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite,
    B: IoBufMut,
    C: TrCancellationToken,
{
    let mut machine = encoder.machine();
    loop {
        // 同解码：每个循环头先响应取消（AGENTS #4）。
        if cancel.is_cancelled() {
            return Err(DriverError::Cancelled);
        }
        let window_len = buf.as_mut_slice().len();
        match machine.feed(buf.as_mut_slice()) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                if written == 0usize || written > window_len {
                    return Err(DriverError::Contract);
                }
                buf = write_all_(&mut writer, buf, written, &cancel).await?;
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
                if written > window_len {
                    return Err(DriverError::Contract);
                }
                // Success：不再需要归还的窗口缓冲，丢给驱动释放即可。
                let _ = write_all_(&mut writer, buf, written, &cancel).await?;
                flush_(&mut writer, &cancel).await?;
                if close {
                    shutdown_(&mut writer, &cancel).await?;
                }
                return Ok(sum);
            }
            Err(err) => {
                // 错误也可能是「写了一半才发现」：有效前缀仍需交给设备。
                let written = err.written();
                if written > 0usize && written <= window_len {
                    let _ = write_all_(&mut writer, buf, written, &cancel).await?;
                }
                return Err(DriverError::Machine(err));
            }
        }
    }
}

/// 编码一个值并 **flush**（不关闭写半部）。
#[gen_may_cancel_future(Encode, pub)]
pub(crate) async fn encode_driver_<'a, T, E, W, B, C>(
    encoder: &'a mut E,
    writer: W,
    buf: B,
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + 'a,
    B: IoBufMut,
    C: TrCancellationToken,
{
    encode_impl_(encoder, writer, buf, false, cancel).await
}

/// 编码一个值、flush 并 **shutdown**（对端读到 EOF）。
#[gen_may_cancel_future(EncodeClose, pub)]
pub(crate) async fn encode_close_driver_<'a, T, E, W, B, C>(
    encoder: &'a mut E,
    writer: W,
    buf: B,
    cancel: C,
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    T: ?Sized + 'a,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + 'a,
    B: IoBufMut,
    C: TrCancellationToken,
{
    encode_impl_(encoder, writer, buf, true, cancel).await
}
