//! 同步 `std::io` 驱动的实现；公开导出与模块文档见
//! [`super::sync`]（`driver::sync`）。
//!
//! # 形状：设备侧扩展 trait
//!
//! 同步路径**不可取消**（阻塞 `read` 无法被令牌打断，取消只能靠设备读超时或
//! 操作系统信号），因此不返回 `*Async`，也不接收取消令牌：
//!
//! * [`XtReadDecode::decode`]：`std::io::Read` 设备的解码扩展；
//! * [`XtWriteEncode::encode`]：`std::io::Write` 设备的编码扩展。
//!
//! 窗口缓冲由调用方提供（`&mut [u8]`），驱动内部不做堆分配。窗口只决定单次
//! `read`/`feed` 的上限，不改变语义；空窗口在「需要进展」时返回
//! [`DriverError::Contract`]，零长消息仍可完成。

use std::io::{Read, Write};

use super::error_::DriverError;
use crate::{
    de::{TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 为所有 `std::io::Read` 设备提供的解码扩展。
///
/// 方法阻塞读取并解码**一条完整消息**；成功时不读取下一条消息。
///
/// # Examples
///
/// 从内存设备（`&[u8]` 实现 `Read`）解码一条消息。下面的 `DoneDecoder` 是一个
/// **立即完成**的最小解码器，只用于演示驱动入口形状：
///
/// ```
/// use abs_denco::{
///     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
///     driver::sync::XtReadDecode,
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
/// let () = empty.decode(DoneDecoder, &mut window).expect("零长消息无需输入");
/// ```
pub trait XtReadDecode: Read {
    /// 阻塞读取并解码一条完整消息，返回 decoder 的输出。
    ///
    /// `window` 是调用方提供的窗口缓冲；窗口越大单次搬运越多，但不改变语义。
    ///
    /// # Errors
    ///
    /// * [`DriverError::Machine`]：格式/状态机错误，错误自身带 `read()` / `sum()`
    ///   偏移；
    /// * [`DriverError::Io`]：设备读错误；
    /// * [`DriverError::UnexpectedEof`]：对端在消息完成前关闭（`sum` 为已消费字节数）；
    /// * [`DriverError::Contract`]：窗口已满但状态机零进展，或调用方给了空窗口而
    ///   消息仍需输入（状态机/驱动 bug 或调用方误用）。
    fn decode<D, T>(
        &mut self,
        decoder: D,
        window: &mut [u8],
    ) -> Result<D::Output, DriverError<D::Error, std::io::Error>>
    where
        D: TrDecoder<T>,
        T: ?Sized,
    {
        decode_impl_(decoder, self, window)
    }
}

impl<R> XtReadDecode for R where R: Read + ?Sized {}

fn decode_impl_<D, T, R>(
    mut decoder: D,
    reader: &mut R,
    buf: &mut [u8],
) -> Result<D::Output, DriverError<D::Error, std::io::Error>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: Read + ?Sized,
{
    let mut filled = 0usize;
    let mut total = 0usize;
    let mut machine = decoder.machine();
    // 先查一次状态：零长消息的机器无需读取输入即可完成（空窗口也允许）。
    let first = machine.status().map_err(DriverError::Machine)?;
    let outcome = if first.total_consumed().is_some() {
        Ok(())
    } else if buf.is_empty() {
        // 空窗口无法提供任何输入；`read` 一个空切片会返回 0，若继续会被误判成
        // EOF，因此这里直接判契约破坏。
        Err(DriverError::Contract)
    } else {
        loop {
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

/// 为所有 `std::io::Write` 设备提供的编码扩展。
///
/// 方法阻塞编码一个值、写出全部字节并 `flush`；不 `shutdown` 设备（是否关闭写
/// 半部由调用方决定）。
///
/// # Examples
///
/// ```
/// use abs_denco::{
///     driver::sync::XtWriteEncode,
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
/// let n = out
///     .encode::<[u8], _>(&mut EmptyEncoder, &mut window)
///     .expect("编码");
/// assert_eq!(n, 0usize);
/// assert!(out.is_empty());
/// ```
pub trait XtWriteEncode: Write {
    /// 阻塞编码一个值并写出全部字节，成功时 `flush`，返回累计写出字节数。
    ///
    /// `window` 是调用方提供的输出窗口。
    ///
    /// # Errors
    ///
    /// * [`DriverError::Machine`]：格式/状态机错误（`err.written()` 之前的前缀已
    ///   写出）；
    /// * [`DriverError::Io`]：设备写 / flush 错误；
    /// * [`DriverError::Contract`]：状态机在有输出空间时零进展（状态机 bug）。
    fn encode<T, E>(
        &mut self,
        encoder: &mut E,
        window: &mut [u8],
    ) -> Result<usize, DriverError<E::Error, std::io::Error>>
    where
        T: ?Sized,
        E: TrEncoder<T>,
    {
        encode_impl_(encoder, self, window)
    }
}

impl<W> XtWriteEncode for W where W: Write + ?Sized {}

fn encode_impl_<T, E, W>(
    encoder: &mut E,
    writer: &mut W,
    buf: &mut [u8],
) -> Result<usize, DriverError<E::Error, std::io::Error>>
where
    T: ?Sized,
    E: TrEncoder<T>,
    W: Write + ?Sized,
{
    let mut machine = encoder.machine();
    loop {
        match machine.feed(buf) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                if written == 0usize {
                    return Err(DriverError::Contract);
                }
                writer.write_all(&buf[..written]).map_err(DriverError::Io)?;
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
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
