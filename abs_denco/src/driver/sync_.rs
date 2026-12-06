//! 同步 `std::io` 驱动的实现；公开导出与模块文档见
//! [`super::sync`]（`driver::sync`）。
//!
//! 窗口缓冲由**调用方**提供（`&mut [u8]`）：驱动自身不做任何堆分配，调用方可以
//! 用栈数组、`Vec`、或复用的长期缓冲。每次 `read` / `feed` 最多使用缓冲的当前
//! 长度；缓冲越大单次搬运越多，但不改变语义。长度为 0 的缓冲在「需要进展」时
//! 返回 [`DriverError::Contract`]（驱动无法继续推进）。

use std::io::{Read, Write};

use crate::{
    de::{TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};

use super::error_::DriverError;

/// 阻塞读取并解码**一条完整消息**。
///
/// `buf` 是调用方提供的窗口缓冲：驱动只把设备读出的字节放进它，不做内部堆分配。
/// 缓冲长度即单次 `read` / `feed` 的上限；`buf = &mut [0u8; 1]` 即最小 1 字节窗口
/// （分窗回归路径），大缓冲则单次搬运更多。
///
/// 设备由调用方按值借出（`&mut R`）；成功返回 decoder 的输出（`D::Output`，
/// 可能是 owned 值或借用 decoder 的 arena 句柄，由 decoder 类型决定）。
///
/// # Errors
///
/// * [`DriverError::Machine`]：格式/状态机错误，错误自身带 `read()` / `sum()`
///   偏移；
/// * [`DriverError::Io`]：设备读错误；
/// * [`DriverError::UnexpectedEof`]：对端在消息完成前关闭（`sum` 为已消费字节数）；
/// * [`DriverError::Contract`]：`buf` 为空却需要读取，或窗口已满但状态机零进展
///   （状态机 bug）。
///
/// # Examples
///
/// 从内存设备（`&[u8]` 实现 `Read`）解码一条消息，窗口由调用方的栈数组提供。
/// 下面的 `DoneDecoder` 是一个**立即完成**的最小解码器，只用于演示驱动入口形状：
///
/// ```
/// use abs_denco::{
///     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
///     driver::sync,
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
/// let mut empty: &[u8] = &[];
/// let mut window = [0u8; 8];
/// let () = sync::decode(DoneDecoder, &mut empty, &mut window).expect("零长消息无需输入");
/// ```
pub fn decode<D, T, R>(
    mut decoder: D,
    reader: &mut R,
    buf: &mut [u8],
) -> Result<D::Output, DriverError<D::Error, std::io::Error>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: Read,
{
    let mut filled = 0usize;
    let mut total = 0usize;
    let mut machine = decoder.machine();
    let outcome = loop {
        let st = machine.status().map_err(DriverError::Machine)?;
        if st.total_consumed().is_some() {
            break Ok(());
        }
        if buf.is_empty() {
            // 需要读取却没有任何窗口空间：驱动无法推进。
            break Err(DriverError::Contract);
        }
        let n = reader.read(&mut buf[filled..]).map_err(DriverError::Io)?;
        if n == 0usize {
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
            // 未消费的尾巴搬到缓冲头部，下一轮继续 append。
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

/// 阻塞编码一个值并写出全部字节，成功时 `flush`。
///
/// `buf` 是调用方提供的输出窗口：状态机最多一次写入 `buf.len()` 字节，驱动随即
/// 把这一段写进设备；驱动自身不做任何堆分配。`buf` 长度为 0 时，若状态机仍有
/// 输出则返回 [`DriverError::Contract`]。
///
/// 返回值是累计写出的字节数。编码器是调用方按 `&mut` 传入的 `TrEncoder`；写出
/// 完成后会 `flush`，但不 `shutdown` 设备（是否关闭写半部由调用方决定）。
///
/// # 泛型锚点
///
/// `T` 只出现在 `E: TrEncoder<T>` 约束里：对具体编码器（如 `StrEncoder`）`T` 由
/// 编码器类型固定，可省略；对格式 wrapper（`JsonEncoder`/`MpEncoder`，其实现是
/// `impl<G, T> TrEncoder<T>` 的 blanket）无法从 `E` 反推 `T`，调用点需写一次
/// 自己的类型：`encode::<Record, _, _>(&mut encoder, &mut writer, &mut buf)`。
///
/// # Errors
///
/// * [`DriverError::Machine`]：格式/状态机错误（`err.written()` 之前的前缀已写出）；
/// * [`DriverError::Io`]：设备写错误；
/// * [`DriverError::Contract`]：状态机在有输出空间时零进展（状态机 bug）。
///
/// # Examples
///
/// ```
/// use abs_denco::{
///     driver::sync,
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
/// let mut out: Vec<u8> = Vec::new();
/// let mut window = [0u8; 8];
/// let n = sync::encode::<[u8], _, _>(&mut EmptyEncoder, &mut out, &mut window)
///     .expect("编码");
/// assert_eq!(n, 0usize);
/// assert!(out.is_empty());
/// ```
pub fn encode<T, E, W>(
    encoder: &mut E,
    writer: &mut W,
    buf: &mut [u8],
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    T: ?Sized,
    E: TrEncoder<T>,
    W: Write,
{
    let mut machine = encoder.machine();
    loop {
        match machine.feed(buf) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                if written == 0usize || written > buf.len() {
                    return Err(DriverError::Contract);
                }
                writer.write_all(&buf[..written]).map_err(DriverError::Io)?;
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
                if written > buf.len() {
                    return Err(DriverError::Contract);
                }
                writer.write_all(&buf[..written]).map_err(DriverError::Io)?;
                writer.flush().map_err(DriverError::Io)?;
                return Ok(sum);
            }
            Err(err) => {
                let written = err.written();
                if written > 0usize && written <= buf.len() {
                    // 失败前的有效前缀仍然写出，便于对端定位；写出失败优先报 Io。
                    writer.write_all(&buf[..written]).map_err(DriverError::Io)?;
                }
                return Err(DriverError::Machine(err));
            }
        }
    }
}
