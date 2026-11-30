//! 1 字节缓冲实验：异步核心 + 可分段字节 sink/source。
//!
//! 这里的 `StreamEncode` / `StreamDecode` 不再要求“一次调用覆盖完整值”，
//! 而是每次只向 sink 写、从 source 读一个可用片段。sink/source 可以是：
//!
//! - `std::io::Write` / `Read`（同步驱动，测试里强制每次只走 1 字节）；
//! - `abs_buff::TrBuffWrite` / `TrBuffRead`（异步 buffex 驱动，测试里 ring
//!   容量为 1）。
//!
//! 同一份 `StreamUser` 编解码实现被两种 sink 驱动，用来回答“v0.2 是否必须
//! 要求整值缓冲”这个问题：不需要，只要核心按段推进即可。

use std::{
    fmt,
    io::{Read, Write},
    string::{String, ToString},
    vec::Vec,
};

use abs_buff::{
    Demand, TrBuffRead, TrBuffWrite,
    buffer::{TrSegmMut, TrSegmRef},
    x_deps::abs_cancel::{NonCancellableToken, TrMayCancel},
};

/// 流式核心错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamError {
    message_: String,
}

impl StreamError {
    /// 用一段文本构造错误。
    pub fn new(message: impl fmt::Display) -> Self {
        Self {
            message_: message.to_string(),
        }
    }
}

impl fmt::Display for StreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message_)
    }
}

impl std::error::Error for StreamError {}

/// 可写的字节 sink；每次调用可以只接受一部分字节。
#[allow(async_fn_in_trait)]
pub trait ByteWrite {
    /// 写入 `bytes`，返回实际接受的字节数；返回 0 表示无法推进。
    async fn write(&mut self, bytes: &[u8]) -> Result<usize, StreamError>;
}

/// 可读的字节 source；每次调用可以只提供一部分字节。
#[allow(async_fn_in_trait)]
pub trait ByteRead {
    /// 读入 `dst`，返回实际读到的字节数；返回 0 表示 EOF。
    async fn read(&mut self, dst: &mut [u8]) -> Result<usize, StreamError>;
}

/// 把 buffex 的 `TrBuffWrite` 适配成 [`ByteWrite`]。
pub struct BuffexWriter<W> {
    inner_: W,
}

impl<W> BuffexWriter<W> {
    /// 包装一个 buffex 写端。
    pub fn new(inner: W) -> Self {
        Self { inner_: inner }
    }

    /// 取回内部写端。
    pub fn into_inner(self) -> W {
        self.inner_
    }
}

impl<W> ByteWrite for BuffexWriter<W>
where
    W: TrBuffWrite<u8>,
{
    async fn write(&mut self, bytes: &[u8]) -> Result<usize, StreamError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let demand = Demand::no_more_than(bytes.len());
        let mut result = self
            .inner_
            .write_async(&demand)
            .may_cancel_with(NonCancellableToken::new())
            .await;
        let moved = match result.as_mut().pick_left() {
            Some(segment) => segment.move_items_from(bytes),
            None => 0,
        };
        if moved == 0
            && let Some(error) = result.pick_right()
        {
            return Err(StreamError::new(format_args!("buffex write: {error}")));
        }
        Ok(moved)
    }
}

/// 把 buffex 的 `TrBuffRead` 适配成 [`ByteRead`]。
pub struct BuffexReader<R> {
    inner_: R,
}

impl<R> BuffexReader<R> {
    /// 包装一个 buffex 读端。
    pub fn new(inner: R) -> Self {
        Self { inner_: inner }
    }

    /// 取回内部读端。
    pub fn into_inner(self) -> R {
        self.inner_
    }
}

impl<R> ByteRead for BuffexReader<R>
where
    R: TrBuffRead<u8>,
{
    async fn read(&mut self, dst: &mut [u8]) -> Result<usize, StreamError> {
        if dst.is_empty() {
            return Ok(0);
        }
        let demand = Demand::no_more_than(dst.len());
        let moved = {
            let mut result = self
                .inner_
                .read_async(&demand)
                .may_cancel_with(NonCancellableToken::new())
                .await;
            match result.as_mut().pick_left() {
                Some(segment) => segment.move_items_to(&mut dst[..]),
                None => 0,
            }
        };
        Ok(moved)
    }
}

/// 把 `std::io::Write` 适配成 [`ByteWrite`]，并限制每次最多写 `max_chunk` 字节。
pub struct StdIoWriter<W> {
    inner_: W,
    max_chunk_: usize,
}

impl<W> StdIoWriter<W> {
    /// 用最大片段长度包装一个 `std::io::Write`。
    pub fn new(inner: W, max_chunk: usize) -> Self {
        Self {
            inner_: inner,
            max_chunk_: max_chunk.max(1),
        }
    }

    /// 取回内部写端。
    pub fn into_inner(self) -> W {
        self.inner_
    }
}

impl<W: Write> ByteWrite for StdIoWriter<W> {
    async fn write(&mut self, bytes: &[u8]) -> Result<usize, StreamError> {
        let count = bytes.len().min(self.max_chunk_);
        if count == 0 {
            return Ok(0);
        }
        self.inner_
            .write(&bytes[..count])
            .map_err(|error| StreamError::new(format_args!("std::io write: {error}")))
    }
}

/// 把 `std::io::Read` 适配成 [`ByteRead`]，并限制每次最多读 `max_chunk` 字节。
pub struct StdIoReader<R> {
    inner_: R,
    max_chunk_: usize,
}

impl<R> StdIoReader<R> {
    /// 用最大片段长度包装一个 `std::io::Read`。
    pub fn new(inner: R, max_chunk: usize) -> Self {
        Self {
            inner_: inner,
            max_chunk_: max_chunk.max(1),
        }
    }

    /// 取回内部读端。
    pub fn into_inner(self) -> R {
        self.inner_
    }
}

impl<R: Read> ByteRead for StdIoReader<R> {
    async fn read(&mut self, dst: &mut [u8]) -> Result<usize, StreamError> {
        let count = dst.len().min(self.max_chunk_);
        if count == 0 {
            return Ok(0);
        }
        self.inner_
            .read(&mut dst[..count])
            .map_err(|error| StreamError::new(format_args!("std::io read: {error}")))
    }
}

/// 流式编码：每次只写 sink 接受的片段。
#[allow(async_fn_in_trait)]
pub trait StreamEncode {
    /// 把值编码到 `sink`。
    async fn encode<W: ByteWrite>(&self, sink: &mut W) -> Result<(), StreamError>;
}

/// 流式解码：每次只从 source 读需要的片段。
#[allow(async_fn_in_trait)]
pub trait StreamDecode: Sized {
    /// 从 `source` 解码一个值。
    async fn decode<R: ByteRead>(source: &mut R) -> Result<Self, StreamError>;
}

async fn write_all_<W: ByteWrite>(sink: &mut W, mut bytes: &[u8]) -> Result<(), StreamError> {
    while !bytes.is_empty() {
        let moved = sink.write(bytes).await?;
        if moved == 0 {
            return Err(StreamError::new("byte sink made no progress"));
        }
        bytes = &bytes[moved..];
    }
    Ok(())
}

async fn read_exact_<R: ByteRead>(source: &mut R, mut dst: &mut [u8]) -> Result<(), StreamError> {
    while !dst.is_empty() {
        let read = source.read(dst).await?;
        if read == 0 {
            return Err(StreamError::new("unexpected end of stream"));
        }
        dst = &mut dst[read..];
    }
    Ok(())
}

async fn write_u8_<W: ByteWrite>(sink: &mut W, value: u8) -> Result<(), StreamError> {
    write_all_(sink, &[value]).await
}

async fn write_u64_<W: ByteWrite>(sink: &mut W, value: u64) -> Result<(), StreamError> {
    if value <= 0x7f {
        write_u8_(sink, value as u8).await
    } else if value <= u8::MAX as u64 {
        write_all_(sink, &[0xcc, value as u8]).await
    } else if value <= u16::MAX as u64 {
        let bytes = (value as u16).to_be_bytes();
        write_all_(sink, &[0xcd, bytes[0], bytes[1]]).await
    } else if value <= u32::MAX as u64 {
        let bytes = (value as u32).to_be_bytes();
        write_all_(
            sink,
            &[0xce, bytes[0], bytes[1], bytes[2], bytes[3]],
        )
        .await
    } else {
        let bytes = value.to_be_bytes();
        write_all_(sink, &[0xcf]).await?;
        write_all_(sink, &bytes).await
    }
}

async fn write_str_<W: ByteWrite>(sink: &mut W, value: &str) -> Result<(), StreamError> {
    let len = value.len();
    if len <= 0x1f {
        write_u8_(sink, 0xa0 | len as u8).await?;
    } else if len <= u8::MAX as usize {
        write_all_(sink, &[0xd9, len as u8]).await?;
    } else if len <= u16::MAX as usize {
        let bytes = (len as u16).to_be_bytes();
        write_all_(sink, &[0xda, bytes[0], bytes[1]]).await?;
    } else {
        let bytes = (len as u32).to_be_bytes();
        write_all_(sink, &[0xdb, bytes[0], bytes[1], bytes[2], bytes[3]]).await?;
    }
    write_all_(sink, value.as_bytes()).await
}

async fn read_u8_<R: ByteRead>(source: &mut R) -> Result<u8, StreamError> {
    let mut buffer = [0u8; 1];
    read_exact_(source, &mut buffer).await?;
    Ok(buffer[0])
}

async fn read_u16_<R: ByteRead>(source: &mut R) -> Result<u16, StreamError> {
    let mut buffer = [0u8; 2];
    read_exact_(source, &mut buffer).await?;
    Ok(u16::from_be_bytes(buffer))
}

async fn read_u32_<R: ByteRead>(source: &mut R) -> Result<u32, StreamError> {
    let mut buffer = [0u8; 4];
    read_exact_(source, &mut buffer).await?;
    Ok(u32::from_be_bytes(buffer))
}

async fn read_u64_<R: ByteRead>(source: &mut R) -> Result<u64, StreamError> {
    let tag = read_u8_(source).await?;
    match tag {
        0x00..=0x7f => Ok(u64::from(tag)),
        0xcc => Ok(u64::from(read_u8_(source).await?)),
        0xcd => Ok(u64::from(read_u16_(source).await?)),
        0xce => Ok(u64::from(read_u32_(source).await?)),
        0xcf => {
            let mut buffer = [0u8; 8];
            read_exact_(source, &mut buffer).await?;
            Ok(u64::from_be_bytes(buffer))
        }
        _ => Err(StreamError::new("expected a MessagePack unsigned integer")),
    }
}

async fn read_str_<R: ByteRead>(source: &mut R) -> Result<String, StreamError> {
    let tag = read_u8_(source).await?;
    let len = match tag {
        0xa0..=0xbf => (tag & 0x1f) as usize,
        0xd9 => read_u8_(source).await? as usize,
        0xda => read_u16_(source).await? as usize,
        0xdb => read_u32_(source).await? as usize,
        _ => return Err(StreamError::new("expected a MessagePack string")),
    };
    let mut bytes = vec![0u8; len];
    read_exact_(source, &mut bytes).await?;
    String::from_utf8(bytes).map_err(|error| StreamError::new(format_args!("invalid UTF-8: {error}")))
}

/// 实验用结构体：map 编码，字段顺序固定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamUser {
    /// 用户 id。
    pub id: u64,
    /// 用户名。
    pub name: String,
    /// 标签。
    pub tags: Vec<u32>,
}

impl StreamEncode for StreamUser {
    async fn encode<W: ByteWrite>(&self, sink: &mut W) -> Result<(), StreamError> {
        write_u8_(sink, 0x83).await?;
        write_str_(sink, "id").await?;
        write_u64_(sink, self.id).await?;
        write_str_(sink, "name").await?;
        write_str_(sink, &self.name).await?;
        write_str_(sink, "tags").await?;
        if self.tags.len() > 0x0f {
            return Err(StreamError::new("probe only supports up to 15 tags"));
        }
        write_u8_(sink, 0x90 | self.tags.len() as u8).await?;
        for tag in &self.tags {
            write_u64_(sink, u64::from(*tag)).await?;
        }
        Ok(())
    }
}

impl StreamDecode for StreamUser {
    async fn decode<R: ByteRead>(source: &mut R) -> Result<Self, StreamError> {
        let count = read_u8_(source).await?;
        if count != 0x83 {
            return Err(StreamError::new("expected a 3-field map"));
        }
        let mut id = None;
        let mut name = None;
        let mut tags = None;
        for _ in 0..3 {
            let key = read_str_(source).await?;
            match key.as_str() {
                "id" => id = Some(read_u64_(source).await?),
                "name" => name = Some(read_str_(source).await?),
                "tags" => {
                    let tag_count = read_u8_(source).await?;
                    if tag_count & 0xf0 != 0x90 {
                        return Err(StreamError::new("expected a MessagePack array"));
                    }
                    let len = (tag_count & 0x0f) as usize;
                    let mut values = Vec::with_capacity(len);
                    for _ in 0..len {
                        values.push(read_u64_(source).await? as u32);
                    }
                    tags = Some(values);
                }
                _ => return Err(StreamError::new("unknown field")),
            }
        }
        Ok(Self {
            id: id.ok_or_else(|| StreamError::new("missing id"))?,
            name: name.ok_or_else(|| StreamError::new("missing name"))?,
            tags: tags.ok_or_else(|| StreamError::new("missing tags"))?,
        })
    }
}
