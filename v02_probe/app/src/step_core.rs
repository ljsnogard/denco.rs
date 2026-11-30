//! 显式 sans-io `Step` 状态机原型。
//!
//! 与 `stream_core` 的 async 递归不同，本模块的核心是**同步状态机**：
//!
//! - `DecodeMachine::step(&mut self, input: &[u8]) -> DecodeStep<T>`：喂入一段
//!   输入，返回 `Done` 或 `NeedMore`；
//! - `EncodeMachine::step(&mut self, output: &mut [u8]) -> EncodeStep`：借出一段
//!   输出，返回 `Done` 或 `NeedOutput`。
//!
//! 状态机不持有 I/O，也不依赖 async；同步驱动用 `std::io` 喂/取 1 字节片段，
//! 异步驱动用 buffex 段喂/取 1 字节片段，二者调用完全相同的 `step`。

use std::{
    fmt,
    io::{Read, Write},
    string::{String, ToString},
    vec::Vec,
};

/// 解码一步的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeStep<T> {
    /// 值已完整；`consumed` 表示本次调用接受了输入中的多少字节。
    Done {
        /// 解出的值。
        value: T,
        /// 本次调用接受的输入字节数。
        consumed: usize,
    },
    /// 还需要更多输入；状态已保存在状态机内。
    NeedMore {
        /// 本次调用接受的输入字节数。
        consumed: usize,
        /// 建议下一次至少再提供的字节数。
        hint: usize,
    },
}

/// 编码一步的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeStep {
    /// 值已完整；`written` 是本次调用写入输出缓冲的字节数。
    Done {
        /// 本次写入的字节数。
        written: usize,
    },
    /// 输出缓冲已满；状态已保存，调用方应刷出 `written` 字节后再调用。
    NeedOutput {
        /// 本次写入的字节数。
        written: usize,
        /// 建议下一次至少提供的输出空间。
        hint: usize,
    },
}

/// 状态机错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepError {
    message_: String,
}

impl StepError {
    /// 用一段文本构造错误。
    pub fn new(message: impl fmt::Display) -> Self {
        Self {
            message_: message.to_string(),
        }
    }
}

impl fmt::Display for StepError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message_)
    }
}

impl std::error::Error for StepError {}

/// 可逐步推进的解码状态机。
pub trait DecodeMachine {
    /// 最终解出的类型。
    type Value;

    /// 喂入一段输入，推进一步。
    fn step(&mut self, input: &[u8]) -> Result<DecodeStep<Self::Value>, StepError>;
}

/// 可逐步推进的编码状态机。
pub trait EncodeMachine {
    /// 借出一段输出，推进一步。
    fn step(&mut self, output: &mut [u8]) -> Result<EncodeStep, StepError>;
}

/// 实验用结构体。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamUser {
    /// 用户 id。
    pub id: u64,
    /// 用户名。
    pub name: String,
    /// 标签。
    pub tags: Vec<u32>,
}

//-- ---- MessagePack 片段编码 -------------------------------------------------

fn u64_bytes_(value: u64, buffer: &mut [u8; 9]) -> usize {
    if value <= 0x7f {
        buffer[0] = value as u8;
        1
    } else if value <= u8::MAX as u64 {
        buffer[0] = 0xcc;
        buffer[1] = value as u8;
        2
    } else if value <= u16::MAX as u64 {
        buffer[0] = 0xcd;
        buffer[1..3].copy_from_slice(&(value as u16).to_be_bytes());
        3
    } else if value <= u32::MAX as u64 {
        buffer[0] = 0xce;
        buffer[1..5].copy_from_slice(&(value as u32).to_be_bytes());
        5
    } else {
        buffer[0] = 0xcf;
        buffer[1..9].copy_from_slice(&value.to_be_bytes());
        9
    }
}

fn str_header_(len: usize, buffer: &mut [u8; 5]) -> Result<usize, StepError> {
    if len <= 0x1f {
        buffer[0] = 0xa0 | len as u8;
        Ok(1)
    } else if len <= u8::MAX as usize {
        buffer[0] = 0xd9;
        buffer[1] = len as u8;
        Ok(2)
    } else if len <= u16::MAX as usize {
        buffer[0] = 0xda;
        buffer[1..3].copy_from_slice(&(len as u16).to_be_bytes());
        Ok(3)
    } else {
        buffer[0] = 0xdb;
        buffer[1..5].copy_from_slice(&(len as u32).to_be_bytes());
        Ok(5)
    }
}

fn array_header_(len: usize) -> Result<u8, StepError> {
    if len <= 0x0f {
        Ok(0x90 | len as u8)
    } else {
        Err(StepError::new("probe only supports arrays up to 15 elements"))
    }
}

//-- ---- 编码状态机 -----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EncodeStage {
    MapHeader,
    KeyId,
    Id,
    KeyName,
    NameHeader,
    NameBody,
    KeyTags,
    TagsHeader,
    Tag,
    Done,
}

/// `StreamUser` 的编码状态机。
pub struct StreamUserEncoder<'a> {
    value_: &'a StreamUser,
    stage_: EncodeStage,
    pending_: [u8; 9],
    pending_len_: usize,
    pending_position_: usize,
    name_position_: usize,
    tag_index_: usize,
}

impl<'a> StreamUserEncoder<'a> {
    /// 从值构造编码状态机。
    pub fn new(value: &'a StreamUser) -> Self {
        Self {
            value_: value,
            stage_: EncodeStage::MapHeader,
            pending_: [0u8; 9],
            pending_len_: 0,
            pending_position_: 0,
            name_position_: 0,
            tag_index_: 0,
        }
    }

    fn set_pending_(&mut self, bytes: &[u8]) {
        self.pending_[..bytes.len()].copy_from_slice(bytes);
        self.pending_len_ = bytes.len();
        self.pending_position_ = 0;
    }
}

impl EncodeMachine for StreamUserEncoder<'_> {
    fn step(&mut self, output: &mut [u8]) -> Result<EncodeStep, StepError> {
        if output.is_empty() {
            return Ok(EncodeStep::NeedOutput {
                written: 0,
                hint: 1,
            });
        }
        let mut written = 0usize;
        loop {
            if written == output.len() {
                return Ok(EncodeStep::NeedOutput {
                    written,
                    hint: 1,
                });
            }
            if self.pending_position_ < self.pending_len_ {
                let remaining = self.pending_len_ - self.pending_position_;
                let space = output.len() - written;
                let count = remaining.min(space);
                output[written..written + count].copy_from_slice(
                    &self.pending_[self.pending_position_..self.pending_position_ + count],
                );
                self.pending_position_ += count;
                written += count;
                continue;
            }
            match self.stage_ {
                EncodeStage::MapHeader => {
                    self.set_pending_(&[0x83]);
                    self.stage_ = EncodeStage::KeyId;
                }
                EncodeStage::KeyId => {
                    self.set_pending_(b"\xa2id");
                    self.stage_ = EncodeStage::Id;
                }
                EncodeStage::Id => {
                    let mut buffer = [0u8; 9];
                    let len = u64_bytes_(self.value_.id, &mut buffer);
                    self.set_pending_(&buffer[..len]);
                    self.stage_ = EncodeStage::KeyName;
                }
                EncodeStage::KeyName => {
                    self.set_pending_(b"\xa4name");
                    self.stage_ = EncodeStage::NameHeader;
                    self.name_position_ = 0;
                }
                EncodeStage::NameHeader => {
                    let mut buffer = [0u8; 5];
                    let len = str_header_(self.value_.name.len(), &mut buffer)?;
                    self.set_pending_(&buffer[..len]);
                    self.stage_ = EncodeStage::NameBody;
                }
                EncodeStage::NameBody => {
                    let bytes = self.value_.name.as_bytes();
                    if self.name_position_ >= bytes.len() {
                        self.stage_ = EncodeStage::KeyTags;
                        continue;
                    }
                    let remaining = bytes.len() - self.name_position_;
                    let space = output.len() - written;
                    let count = remaining.min(space);
                    output[written..written + count].copy_from_slice(
                        &bytes[self.name_position_..self.name_position_ + count],
                    );
                    self.name_position_ += count;
                    written += count;
                }
                EncodeStage::KeyTags => {
                    self.set_pending_(b"\xa4tags");
                    self.stage_ = EncodeStage::TagsHeader;
                }
                EncodeStage::TagsHeader => {
                    self.set_pending_(&[array_header_(self.value_.tags.len())?]);
                    self.stage_ = EncodeStage::Tag;
                    self.tag_index_ = 0;
                }
                EncodeStage::Tag => {
                    if self.tag_index_ >= self.value_.tags.len() {
                        self.stage_ = EncodeStage::Done;
                        continue;
                    }
                    let tag = u64::from(self.value_.tags[self.tag_index_]);
                    let mut buffer = [0u8; 9];
                    let len = u64_bytes_(tag, &mut buffer);
                    self.set_pending_(&buffer[..len]);
                    self.tag_index_ += 1;
                }
                EncodeStage::Done => return Ok(EncodeStep::Done { written }),
            }
        }
    }
}

//-- ---- 解码状态机 -----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodeStage {
    StructHeader,
    Key,
    Id,
    Name,
    TagsHeader,
    Tag,
    Done,
}

fn parse_u64_(input: &[u8]) -> Option<(u64, usize)> {
    let tag = *input.first()?;
    match tag {
        0x00..=0x7f => Some((u64::from(tag), 1)),
        0xcc => Some((u64::from(*input.get(1)?), 2)),
        0xcd => {
            let bytes = input.get(1..3)?;
            Some((u64::from(u16::from_be_bytes([bytes[0], bytes[1]])), 3))
        }
        0xce => {
            let bytes = input.get(1..5)?;
            Some((
                u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
                5,
            ))
        }
        0xcf => {
            let bytes = input.get(1..9)?;
            Some((
                u64::from_be_bytes([
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6],
                    bytes[7],
                ]),
                9,
            ))
        }
        _ => None,
    }
}

fn parse_str_(input: &[u8]) -> Option<(String, usize)> {
    let tag = *input.first()?;
    let (len, header) = match tag {
        0xa0..=0xbf => ((tag & 0x1f) as usize, 1usize),
        0xd9 => (*input.get(1)? as usize, 2usize),
        0xda => {
            let bytes = input.get(1..3)?;
            (u16::from_be_bytes([bytes[0], bytes[1]]) as usize, 3)
        }
        0xdb => {
            let bytes = input.get(1..5)?;
            (
                u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize,
                5,
            )
        }
        _ => return None,
    };
    let body = input.get(header..header + len)?;
    let text = std::str::from_utf8(body).ok()?.to_string();
    Some((text, header + len))
}

/// `StreamUser` 的解码状态机。
///
/// 结构头 `0x83` 表示带字段名的 map，`0x93` 表示位置数组；状态机据此选择
/// 按名匹配或按声明顺序匹配。字段级进度保存在 `stage_`，输入按需缓存在
/// `buffer_`；字段未完整时返回 `NeedMore`，下次从同一字段继续。
pub struct StreamUserDecoder {
    buffer_: Vec<u8>,
    stage_: DecodeStage,
    named_: bool,
    id_: Option<u64>,
    name_: Option<String>,
    tags_: Vec<u32>,
    array_len_: usize,
    tag_index_: usize,
}

impl StreamUserDecoder {
    /// 创建解码状态机。
    pub fn new() -> Self {
        Self {
            buffer_: Vec::new(),
            stage_: DecodeStage::StructHeader,
            named_: false,
            id_: None,
            name_: None,
            tags_: Vec::new(),
            array_len_: 0,
            tag_index_: 0,
        }
    }

    fn need_more_(&mut self, consumed: usize) -> Result<DecodeStep<StreamUser>, StepError> {
        Ok(DecodeStep::NeedMore {
            consumed,
            hint: 1,
        })
    }
}

impl Default for StreamUserDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl DecodeMachine for StreamUserDecoder {
    type Value = StreamUser;

    fn step(&mut self, input: &[u8]) -> Result<DecodeStep<Self::Value>, StepError> {
        self.buffer_.extend_from_slice(input);
        let mut position = 0usize;
        loop {
            match self.stage_ {
                DecodeStage::StructHeader => {
                    let Some(&tag) = self.buffer_.get(position) else {
                        return self.need_more_(input.len());
                    };
                    position += 1;
                    match tag {
                        0x83 => {
                            self.named_ = true;
                            self.stage_ = DecodeStage::Key;
                        }
                        0x93 => {
                            self.named_ = false;
                            self.stage_ = DecodeStage::Id;
                        }
                        _ => {
                            return Err(StepError::new(
                                "expected a 3-field map or array",
                            ))
                        }
                    }
                }
                DecodeStage::Key => {
                    let Some((key, used)) = parse_str_(&self.buffer_[position..]) else {
                        self.buffer_.drain(..position);
                        return self.need_more_(input.len());
                    };
                    position += used;
                    self.stage_ = match key.as_str() {
                        "id" => DecodeStage::Id,
                        "name" => DecodeStage::Name,
                        "tags" => DecodeStage::TagsHeader,
                        _ => return Err(StepError::new("unknown field")),
                    };
                }
                DecodeStage::Id => {
                    let Some((value, used)) = parse_u64_(&self.buffer_[position..]) else {
                        self.buffer_.drain(..position);
                        return self.need_more_(input.len());
                    };
                    position += used;
                    self.id_ = Some(value);
                    self.stage_ = if self.named_ {
                        DecodeStage::Key
                    } else {
                        DecodeStage::Name
                    };
                }
                DecodeStage::Name => {
                    let Some((value, used)) = parse_str_(&self.buffer_[position..]) else {
                        self.buffer_.drain(..position);
                        return self.need_more_(input.len());
                    };
                    position += used;
                    self.name_ = Some(value);
                    self.stage_ = if self.named_ {
                        DecodeStage::Key
                    } else {
                        DecodeStage::TagsHeader
                    };
                }
                DecodeStage::TagsHeader => {
                    let Some(&tag) = self.buffer_.get(position) else {
                        self.buffer_.drain(..position);
                        return self.need_more_(input.len());
                    };
                    if !matches!(tag, 0x90..=0x9f) {
                        return Err(StepError::new("expected a MessagePack array"));
                    }
                    position += 1;
                    self.array_len_ = (tag & 0x0f) as usize;
                    self.tag_index_ = 0;
                    self.stage_ = if self.array_len_ == 0 {
                        DecodeStage::Done
                    } else {
                        DecodeStage::Tag
                    };
                }
                DecodeStage::Tag => {
                    let Some((value, used)) = parse_u64_(&self.buffer_[position..]) else {
                        self.buffer_.drain(..position);
                        return self.need_more_(input.len());
                    };
                    position += used;
                    self.tags_.push(value as u32);
                    self.tag_index_ += 1;
                    if self.tag_index_ >= self.array_len_ {
                        self.stage_ = DecodeStage::Done;
                    }
                }
                DecodeStage::Done => {
                    let value = StreamUser {
                        id: self.id_.ok_or_else(|| StepError::new("missing id"))?,
                        name: self
                            .name_
                            .take()
                            .ok_or_else(|| StepError::new("missing name"))?,
                        tags: core::mem::take(&mut self.tags_),
                    };
                    self.buffer_.drain(..position);
                    return Ok(DecodeStep::Done {
                        value,
                        consumed: input.len(),
                    });
                }
            }
        }
    }
}

//-- ---- 同步驱动 -------------------------------------------------------------

/// 用 `std::io::Write` 驱动编码状态机；`chunk` 是每次借出的输出片段大小。
///
/// # Errors
///
/// 状态机错误或底层写入失败时返回错误。
pub fn encode_sync<M, W>(machine: &mut M, writer: &mut W, chunk: usize) -> Result<(), StepError>
where
    M: EncodeMachine,
    W: Write,
{
    let mut buffer = vec![0u8; chunk.max(1)];
    loop {
        match machine.step(&mut buffer)? {
            EncodeStep::Done { written } => {
                writer
                    .write_all(&buffer[..written])
                    .map_err(|error| StepError::new(format_args!("std::io write: {error}")))?;
                return Ok(());
            }
            EncodeStep::NeedOutput { written, .. } => {
                writer
                    .write_all(&buffer[..written])
                    .map_err(|error| StepError::new(format_args!("std::io write: {error}")))?;
            }
        }
    }
}

/// 用 `std::io::Read` 驱动解码状态机；`chunk` 是每次喂入的输入片段大小。
///
/// # Errors
///
/// 状态机错误或底层读取失败/EOF 时返回错误。
pub fn decode_sync<M, R>(machine: &mut M, reader: &mut R, chunk: usize) -> Result<M::Value, StepError>
where
    M: DecodeMachine,
    R: Read,
{
    let mut buffer = vec![0u8; chunk.max(1)];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| StepError::new(format_args!("std::io read: {error}")))?;
        if read == 0 {
            return Err(StepError::new("unexpected end of input"));
        }
        match machine.step(&buffer[..read])? {
            DecodeStep::Done { value, .. } => return Ok(value),
            DecodeStep::NeedMore { .. } => {}
        }
    }
}
