//! 驱动层：把 sans-io 核心接到同步 / 异步字节流上。
//!
//! 格式通过 [`EncoderSpec`] / [`DecoderSpec`] 提供「如何构造编解码器」；
//! 驱动层只负责帧缓冲与 I/O。因此同一套驱动可以同时服务 MessagePack 和
//! JSON，而格式/类型代码完全不需要知道同步还是异步。

use core::{
    fmt,
    future::{poll_fn, Future},
    pin::pin,
    task::{Context, Poll, Waker},
};
use std::{io, io::Read, io::Write, vec::Vec};

use v02_core::{
    buf::{Input, Output},
    de::{Decode, Decoder},
    error::{Error, FormatError},
    ser::{Encode, Encoder},
};

use crate::{
    mini_json::{JsonDecoder, JsonEncoder, JsonError},
    mini_mp::{MpDecoder, MpEncoder, MpError},
};

fn io_error_(error: impl fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

/// 编码器工厂。
pub trait EncoderSpec {
    /// 格式错误类型。
    type Error: FormatError;

    /// 该格式的编码器类型。
    type Encoder<'o>: Encoder<'o, Error = Self::Error>;

    /// 从输出窗口构造编码器。
    fn make<'o>(output: Output<'o>) -> Self::Encoder<'o>;
}

/// 解码器工厂。
pub trait DecoderSpec {
    /// 格式错误类型。
    type Error: FormatError;

    /// 该格式的解码器类型。
    type Decoder<'i>: Decoder<'i, Error = Self::Error>;

    /// 构造解码器。
    fn make<'i>() -> Self::Decoder<'i>;
}

/// MessagePack 格式标记。
pub struct MpFormat;

impl EncoderSpec for MpFormat {
    type Error = MpError;
    type Encoder<'o> = MpEncoder<'o>;

    fn make<'o>(output: Output<'o>) -> Self::Encoder<'o> {
        MpEncoder::new(output)
    }
}

impl DecoderSpec for MpFormat {
    type Error = MpError;
    type Decoder<'i> = MpDecoder;

    fn make<'i>() -> Self::Decoder<'i> {
        MpDecoder
    }
}

/// JSON 格式标记。
pub struct JsonFormat;

impl EncoderSpec for JsonFormat {
    type Error = JsonError;
    type Encoder<'o> = JsonEncoder<'o>;

    fn make<'o>(output: Output<'o>) -> Self::Encoder<'o> {
        JsonEncoder::new(output)
    }
}

impl DecoderSpec for JsonFormat {
    type Error = JsonError;
    type Decoder<'i> = JsonDecoder;

    fn make<'i>() -> Self::Decoder<'i> {
        JsonDecoder::new()
    }
}

/// 用指定格式编码到可复用缓冲区。
///
/// # Errors
///
/// 格式拒绝该值时返回错误；输出不足时扩容后重试。
pub fn encode_into_with<F, T>(value: &T, buffer: &mut Vec<u8>) -> Result<(), Error<F::Error>>
where
    F: EncoderSpec,
    T: Encode + ?Sized,
{
    if buffer.is_empty() {
        buffer.resize(256, 0);
    }
    loop {
        let capacity = buffer.len();
        let result = {
            let mut encoder = F::make(Output::new(&mut buffer[..]));
            value
                .encode(&mut encoder)
                .map(|()| encoder.output().position())
        };
        match result {
            Ok(written) => {
                buffer.truncate(written);
                return Ok(());
            }
            Err(Error::OutputFull) => {
                buffer.resize(capacity.saturating_mul(2).max(1), 0);
            }
            Err(error) => return Err(error),
        }
    }
}

/// 用指定格式把值编码成字节。
///
/// # Errors
///
/// 格式拒绝该值时返回错误。
pub fn to_vec_with<F, T>(value: &T) -> Result<Vec<u8>, Error<F::Error>>
where
    F: EncoderSpec,
    T: Encode + ?Sized,
{
    let mut buffer = Vec::new();
    encode_into_with::<F, T>(value, &mut buffer)?;
    Ok(buffer)
}

/// 用指定格式从字节切片解码一个值。
///
/// 输入寿命 `'i` 与 arena 寿命 `'a` 相互独立：结果只借用 arena。
///
/// # Errors
///
/// 输入不完整、格式不合法或 arena 分配失败时返回错误。
pub fn from_slice_with<'a, 'i, F, T, Ctx>(
    bytes: &'i [u8],
    arena: &'a Ctx,
) -> Result<T, Error<F::Error>>
where
    F: DecoderSpec,
    T: Decode<'a, Ctx>,
{
    let mut input = Input::new(bytes);
    let mut decoder = F::make();
    let value = T::decode(&mut decoder, &mut input, arena)?;
    if input.remaining() != 0 {
        return Err(Error::custom("trailing bytes after value"));
    }
    Ok(value)
}

/// 用指定格式编码长度前缀帧：4 字节大端长度 + 负载。
///
/// # Errors
///
/// 值无法编码或长度超过 `u32` 时返回错误。
pub fn to_frame_with<F, T>(value: &T) -> Result<Vec<u8>, Error<F::Error>>
where
    F: EncoderSpec,
    T: Encode + ?Sized,
{
    let body = to_vec_with::<F, T>(value)?;
    let len = u32::try_from(body.len())
        .map_err(|_| Error::custom("frame body exceeds u32::MAX"))?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// 用指定格式从一个完整帧解码一个值。
///
/// # Errors
///
/// 帧不完整、长度不匹配或负载不合法时返回错误。
pub fn from_frame_with<'a, 'i, F, T, Ctx>(
    frame: &'i [u8],
    arena: &'a Ctx,
) -> Result<T, Error<F::Error>>
where
    F: DecoderSpec,
    T: Decode<'a, Ctx>,
{
    if frame.len() < 4 {
        return Err(Error::Incomplete);
    }
    let len = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    let body = frame.get(4..4 + len).ok_or(Error::Incomplete)?;
    if 4 + len != frame.len() {
        return Err(Error::custom("frame length does not match payload"));
    }
    from_slice_with::<F, T, Ctx>(body, arena)
}

/// 同步写入一个帧。
///
/// # Errors
///
/// 编码失败或底层写入失败时返回 I/O 错误。
pub fn write_frame_sync_with<F, W, T>(writer: &mut W, value: &T) -> io::Result<()>
where
    F: EncoderSpec,
    W: Write,
    T: Encode + ?Sized,
{
    let frame = to_frame_with::<F, T>(value).map_err(io_error_)?;
    writer.write_all(&frame)
}

/// 同步读取一个帧并解码。
///
/// # Errors
///
/// 读取失败、帧不完整或解码失败时返回 I/O 错误。
pub fn read_frame_sync_with<'a, F, R, T, Ctx>(reader: &mut R, arena: &'a Ctx) -> io::Result<T>
where
    F: DecoderSpec,
    R: Read,
    T: Decode<'a, Ctx>,
{
    let mut len_bytes = [0u8; 4];
    reader.read_exact(&mut len_bytes)?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    from_slice_with::<F, T, Ctx>(&body, arena).map_err(io_error_)
}

/// 最小异步读接口；与 `tokio::io::AsyncRead` 同形。
pub trait AsyncRead {
    /// 尝试读取；无数据时返回 [`Poll::Pending`]。
    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>>;
}

/// 最小异步写接口；与 `tokio::io::AsyncWrite` 同形。
pub trait AsyncWrite {
    /// 尝试写入；缓冲满时返回 [`Poll::Pending`]。
    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>>;

    /// 刷出内部缓冲。
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
}

async fn read_exact_async<R>(reader: &mut R, mut buf: &mut [u8]) -> io::Result<()>
where
    R: AsyncRead + ?Sized,
{
    while !buf.is_empty() {
        let read = poll_fn(|cx| reader.poll_read(cx, buf)).await?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[read..];
    }
    Ok(())
}

async fn write_all_async<W>(writer: &mut W, mut buf: &[u8]) -> io::Result<()>
where
    W: AsyncWrite + ?Sized,
{
    while !buf.is_empty() {
        let written = poll_fn(|cx| writer.poll_write(cx, buf)).await?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[written..];
    }
    poll_fn(|cx| writer.poll_flush(cx)).await
}

/// 异步写入一个帧。
///
/// 编码在 async 之前同步完成；异步部分只负责字节搬运，因此与同步驱动共享
/// 完全相同的格式和类型代码。
///
/// # Errors
///
/// 编码失败或底层写入失败时返回 I/O 错误。
pub async fn write_frame_async_with<F, W, T>(writer: &mut W, value: &T) -> io::Result<()>
where
    F: EncoderSpec,
    W: AsyncWrite + ?Sized,
    T: Encode + ?Sized,
{
    let frame = to_frame_with::<F, T>(value).map_err(io_error_)?;
    write_all_async(writer, &frame).await
}

/// 异步读取一个帧并解码。
///
/// # Errors
///
/// 读取失败、帧不完整或解码失败时返回 I/O 错误。
pub async fn read_frame_async_with<'a, F, R, T, Ctx>(
    reader: &mut R,
    arena: &'a Ctx,
) -> io::Result<T>
where
    F: DecoderSpec,
    R: AsyncRead + ?Sized,
    T: Decode<'a, Ctx>,
{
    let mut len_bytes = [0u8; 4];
    read_exact_async(reader, &mut len_bytes).await?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    let mut body = vec![0u8; len];
    read_exact_async(reader, &mut body).await?;
    from_slice_with::<F, T, Ctx>(&body, arena).map_err(io_error_)
}

/// 用 MessagePack 编码成字节。
///
/// # Errors
///
/// 格式拒绝该值时返回错误。
pub fn to_vec<T: Encode + ?Sized>(value: &T) -> Result<Vec<u8>, Error<MpError>> {
    to_vec_with::<MpFormat, T>(value)
}

/// 用 MessagePack 从字节切片解码。
///
/// # Errors
///
/// 输入不完整、格式不合法或 arena 分配失败时返回错误。
pub fn from_slice<'a, 'i, T, Ctx>(bytes: &'i [u8], arena: &'a Ctx) -> Result<T, Error<MpError>>
where
    T: Decode<'a, Ctx>,
{
    from_slice_with::<MpFormat, T, Ctx>(bytes, arena)
}

/// 用 MessagePack 编码为帧。
///
/// # Errors
///
/// 值无法编码时返回错误。
pub fn to_frame<T: Encode + ?Sized>(value: &T) -> Result<Vec<u8>, Error<MpError>> {
    to_frame_with::<MpFormat, T>(value)
}

/// 用 MessagePack 从帧解码。
///
/// # Errors
///
/// 帧不完整或负载不合法时返回错误。
pub fn from_frame<'a, 'i, T, Ctx>(frame: &'i [u8], arena: &'a Ctx) -> Result<T, Error<MpError>>
where
    T: Decode<'a, Ctx>,
{
    from_frame_with::<MpFormat, T, Ctx>(frame, arena)
}

/// 用 MessagePack 同步写帧。
///
/// # Errors
///
/// 编码或写入失败时返回 I/O 错误。
pub fn write_frame_sync<W, T>(writer: &mut W, value: &T) -> io::Result<()>
where
    W: Write,
    T: Encode + ?Sized,
{
    write_frame_sync_with::<MpFormat, W, T>(writer, value)
}

/// 用 MessagePack 同步读帧。
///
/// # Errors
///
/// 读取或解码失败时返回 I/O 错误。
pub fn read_frame_sync<'a, R, T, Ctx>(reader: &mut R, arena: &'a Ctx) -> io::Result<T>
where
    R: Read,
    T: Decode<'a, Ctx>,
{
    read_frame_sync_with::<MpFormat, R, T, Ctx>(reader, arena)
}

/// 用 MessagePack 异步写帧。
///
/// # Errors
///
/// 编码或写入失败时返回 I/O 错误。
pub async fn write_frame_async<W, T>(writer: &mut W, value: &T) -> io::Result<()>
where
    W: AsyncWrite + ?Sized,
    T: Encode + ?Sized,
{
    write_frame_async_with::<MpFormat, W, T>(writer, value).await
}

/// 用 MessagePack 异步读帧。
///
/// # Errors
///
/// 读取或解码失败时返回 I/O 错误。
pub async fn read_frame_async<'a, R, T, Ctx>(reader: &mut R, arena: &'a Ctx) -> io::Result<T>
where
    R: AsyncRead + ?Sized,
    T: Decode<'a, Ctx>,
{
    read_frame_async_with::<MpFormat, R, T, Ctx>(reader, arena).await
}

/// 内存内异步字节流，用于测试 `Pending` 路径。
pub struct MemoryAsyncIo {
    read_: Vec<u8>,
    read_position_: usize,
    written_: Vec<u8>,
    pending_reads_: usize,
    pending_writes_: usize,
}

impl MemoryAsyncIo {
    /// 从待读字节构造。
    pub fn new(read: Vec<u8>) -> Self {
        Self {
            read_: read,
            read_position_: 0,
            written_: Vec::new(),
            pending_reads_: 0,
            pending_writes_: 0,
        }
    }

    /// 读取到的全部写入字节。
    pub fn written(&self) -> &[u8] {
        &self.written_
    }

    /// 让接下来的 `count` 次读返回 `Pending`。
    pub fn set_pending_reads(&mut self, count: usize) {
        self.pending_reads_ = count;
    }

    /// 让接下来的 `count` 次写返回 `Pending`。
    pub fn set_pending_writes(&mut self, count: usize) {
        self.pending_writes_ = count;
    }
}

impl AsyncRead for MemoryAsyncIo {
    fn poll_read(
        &mut self,
        _cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if self.pending_reads_ > 0 {
            self.pending_reads_ -= 1;
            return Poll::Pending;
        }
        let remaining = &self.read_[self.read_position_..];
        let count = remaining.len().min(buf.len());
        buf[..count].copy_from_slice(&remaining[..count]);
        self.read_position_ += count;
        Poll::Ready(Ok(count))
    }
}

impl AsyncWrite for MemoryAsyncIo {
    fn poll_write(
        &mut self,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.pending_writes_ > 0 {
            self.pending_writes_ -= 1;
            return Poll::Pending;
        }
        let count = buf.len().min(3);
        self.written_.extend_from_slice(&buf[..count]);
        Poll::Ready(Ok(count))
    }

    fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// 立即就绪的测试执行器；`Pending` 时让出线程后重试。
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut context = Context::from_waker(Waker::noop());
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}
