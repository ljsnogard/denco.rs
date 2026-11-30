//! 修正后的 decode 原型：增量 token 操作、`finish()` 输出句柄、无输入字节暂存。
//!
//! 三个关键点：
//!
//! 1. `DecodeStep` 不携带最终值：`Done { consumed }` 只表示完成；驱动随后调用
//!    `DecodeState::finish()` 取 `Output`。`Output` 可以是 `T`、`&'a mut T` 或
//!    arena 句柄，因此不强制把大对象/arena 对象复制出来。
//! 2. 格式操作的 `NeedMore { consumed }` 允许 `consumed > 0`：操作消费已看到的
//!    字节并保存解析进度；1 字节 ring 可以逐步喂，不需要先攒完整字段。
//! 3. 类型状态机不保存输入字节流；字符串/字节容器边解边写目标。`DecodeCtx`
//!    只持有固定大小的 field-name scratch 与 arena，不持有 `Vec<u8>` 段链。

use std::{
    fmt,
    io::Read,
    string::{String, ToString},
    vec::Vec,
};

use crate::layered_core::{StructMode, User};

/// 一步格式操作的输出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpStep<T> {
    /// 本次操作完成。
    Done {
        /// 操作结果。
        value: T,
        /// 本次消费的输入字节数。
        consumed: usize,
    },
    /// 本次操作尚未完成；已消费的字节可以丢弃，状态已保存在格式解码器内。
    NeedMore {
        /// 本次消费的输入字节数；可以大于 0。
        consumed: usize,
        /// 下一次建议提供的字节数。
        hint: usize,
    },
}

/// 类型解码状态机的一步结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeStep {
    /// 值已完整；`consumed` 是本次消费的输入字节数。
    Done {
        /// 本次消费的输入字节数。
        consumed: usize,
    },
    /// 仍需输入；已消费的字节可以丢弃。
    NeedMore {
        /// 本次消费的输入字节数。
        consumed: usize,
        /// 下一次建议提供的字节数。
        hint: usize,
    },
}

/// 解码错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    message_: String,
}

impl DecodeError {
    /// 用一段文本构造错误。
    pub fn new(message: impl fmt::Display) -> Self {
        Self {
            message_: message.to_string(),
        }
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message_)
    }
}

impl std::error::Error for DecodeError {}

/// 结构头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructHeader {
    /// Named / Positional。
    pub mode: StructMode,
    /// 字段数。
    pub len: usize,
}

/// 字段头结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldHeader {
    /// Named：名字已写入 `DecodeCtx` 的 scratch。
    Named,
    /// Positional：没有名字，按索引匹配。
    Positional,
}

/// 固定大小的字段名 scratch，避免为字段名分配堆内存。
#[derive(Debug)]
pub struct FieldNameBuf {
    bytes_: [u8; 64],
    len_: usize,
}

impl FieldNameBuf {
    /// 创建空缓冲。
    pub fn new() -> Self {
        Self {
            bytes_: [0u8; 64],
            len_: 0,
        }
    }

    fn clear_(&mut self) {
        self.len_ = 0;
    }

    fn push_(&mut self, byte: u8) -> Result<(), DecodeError> {
        if self.len_ >= self.bytes_.len() {
            return Err(DecodeError::new("field name exceeds 64-byte scratch"));
        }
        self.bytes_[self.len_] = byte;
        self.len_ += 1;
        Ok(())
    }

    /// 当前字段名。
    pub fn as_str(&self) -> Result<&str, DecodeError> {
        std::str::from_utf8(&self.bytes_[..self.len_])
            .map_err(|error| DecodeError::new(format_args!("invalid field name: {error}")))
    }
}

impl Default for FieldNameBuf {
    fn default() -> Self {
        Self::new()
    }
}

/// 格式解码操作的接口。
///
/// 每个方法只处理一个逻辑操作；未完成时返回 `NeedMore { consumed }`，可以已经
/// 消费部分字节。实现保存自己的偏解析状态（数字 tag/缓冲、字符串剩余长度等）。
pub trait FormatDecode {
    /// 读结构头。
    fn struct_header(&mut self, input: &[u8]) -> Result<OpStep<StructHeader>, DecodeError>;

    /// 读字段头；Named 时把名字写入 `name` scratch。
    fn field_header(
        &mut self,
        input: &[u8],
        name: &mut FieldNameBuf,
    ) -> Result<OpStep<FieldHeader>, DecodeError>;

    /// 读 `u64`。
    fn u64(&mut self, input: &[u8]) -> Result<OpStep<u64>, DecodeError>;

    /// 读字符串头，返回长度。
    fn str_header(&mut self, input: &[u8]) -> Result<OpStep<usize>, DecodeError>;

    /// 读一段字符串正文；调用方按 `str_header` 返回的长度循环。
    fn str_chunk<'i>(&mut self, input: &'i [u8]) -> Result<OpStep<&'i [u8]>, DecodeError>;

    /// 读序列头，返回长度。
    fn seq_header(&mut self, input: &[u8]) -> Result<OpStep<usize>, DecodeError>;

    /// 读结构尾（MessagePack 无字节）。
    fn end_struct(&mut self, input: &[u8]) -> Result<OpStep<()>, DecodeError>;
}

/// 解码上下文：格式解码器 + 固定 scratch；不持有输入流。
pub struct DecodeCtx<'a, F> {
    format_: &'a mut F,
    name_: FieldNameBuf,
}

impl<'a, F: FormatDecode> DecodeCtx<'a, F> {
    /// 用格式解码器构造上下文。
    pub fn new(format: &'a mut F) -> Self {
        Self {
            format_: format,
            name_: FieldNameBuf::new(),
        }
    }

    /// 读结构头。
    pub fn struct_header(&mut self, input: &[u8]) -> Result<OpStep<StructHeader>, DecodeError> {
        self.format_.struct_header(input)
    }

    /// 读字段头。
    pub fn field_header(
        &mut self,
        input: &[u8],
    ) -> Result<OpStep<FieldHeader>, DecodeError> {
        // scratch 由格式实现只在「新字段开始」时清空；续读不能清空，否则会
        // 丢掉上一轮已经读入的字段名前缀。
        self.format_.field_header(input, &mut self.name_)
    }

    /// 当前字段名（Named 模式）。
    pub fn field_name(&self) -> Result<&str, DecodeError> {
        self.name_.as_str()
    }

    /// 读 `u64`。
    pub fn u64(&mut self, input: &[u8]) -> Result<OpStep<u64>, DecodeError> {
        self.format_.u64(input)
    }

    /// 读字符串头。
    pub fn str_header(&mut self, input: &[u8]) -> Result<OpStep<usize>, DecodeError> {
        self.format_.str_header(input)
    }

    /// 读字符串正文片段。
    pub fn str_chunk<'i>(
        &mut self,
        input: &'i [u8],
    ) -> Result<OpStep<&'i [u8]>, DecodeError> {
        self.format_.str_chunk(input)
    }

    /// 读序列头。
    pub fn seq_header(&mut self, input: &[u8]) -> Result<OpStep<usize>, DecodeError> {
        self.format_.seq_header(input)
    }

    /// 读结构尾。
    pub fn end_struct(&mut self, input: &[u8]) -> Result<OpStep<()>, DecodeError> {
        self.format_.end_struct(input)
    }
}

/// 类型解码状态机。
///
/// `Done` 不携带值；`finish` 返回 `Output`，避免强制把 Arena/堆上的大对象搬出来。
pub trait DecodeState {
    /// 完成时交给驱动的结果，可以是 `T`、`&'a mut T` 或 arena 句柄。
    type Output;

    /// 推进状态机。
    fn step<F: FormatDecode>(
        &mut self,
        context: &mut DecodeCtx<'_, F>,
        input: &[u8],
    ) -> Result<DecodeStep, DecodeError>;

    /// 取最终输出；只在 `Done` 后调用。
    fn finish<F: FormatDecode>(
        self,
        context: &mut DecodeCtx<'_, F>,
    ) -> Result<Self::Output, DecodeError>;
}

//-- ---- MessagePack 格式解码器 ----------------------------------------------

#[derive(Debug, Default)]
struct NumberParse {
    tag_: Option<u8>,
    buffer_: [u8; 8],
    length_: usize,
    position_: usize,
}

#[derive(Debug, Default)]
struct HeaderParse {
    tag_: Option<u8>,
    buffer_: [u8; 4],
    length_: usize,
    position_: usize,
}

/// MessagePack 的增量格式解码器。
pub struct MpDecoder {
    number_: NumberParse,
    string_header_: HeaderParse,
    field_header_: HeaderParse,
    string_remaining_: usize,
    field_remaining_: usize,
    mode_: StructMode,
    struct_len_: usize,
}

impl MpDecoder {
    /// 创建解码器。
    pub fn new() -> Self {
        Self {
            number_: NumberParse::default(),
            string_header_: HeaderParse::default(),
            field_header_: HeaderParse::default(),
            string_remaining_: 0,
            field_remaining_: 0,
            mode_: StructMode::Positional,
            struct_len_: 0,
        }
    }

    fn reset_header_(header: &mut HeaderParse, tag: u8) -> usize {
        header.tag_ = Some(tag);
        header.position_ = 0;
        header.length_ = match tag {
            0xd9 | 0xda => {
                if tag == 0xd9 {
                    1
                } else {
                    2
                }
            }
            0xdb => 4,
            _ => 0,
        };
        header.length_
    }

    fn read_header_(
        header: &mut HeaderParse,
        input: &[u8],
    ) -> Result<OpStep<usize>, DecodeError> {
        let mut consumed = 0usize;
        if header.tag_.is_none() {
            let Some(&tag) = input.first() else {
                return Ok(OpStep::NeedMore {
                    consumed: 0,
                    hint: 1,
                });
            };
            consumed = 1;
            let need = Self::reset_header_(header, tag);
            if need == 0 {
                if matches!(tag, 0xa0..=0xbf) {
                    header.tag_ = None;
                    return Ok(OpStep::Done {
                        value: (tag & 0x1f) as usize,
                        consumed,
                    });
                }
                return Err(DecodeError::new("expected a MessagePack string header"));
            }
        }
        while header.position_ < header.length_ {
            let Some(&byte) = input.get(consumed) else {
                return Ok(OpStep::NeedMore {
                    consumed,
                    hint: header.length_ - header.position_,
                });
            };
            header.buffer_[header.position_] = byte;
            header.position_ += 1;
            consumed += 1;
        }
        let tag = header.tag_.unwrap_or(0);
        let len = match tag {
            0xa0..=0xbf => (tag & 0x1f) as usize,
            0xd9 => header.buffer_[0] as usize,
            0xda => u16::from_be_bytes([header.buffer_[0], header.buffer_[1]]) as usize,
            0xdb => u32::from_be_bytes([
                header.buffer_[0],
                header.buffer_[1],
                header.buffer_[2],
                header.buffer_[3],
            ]) as usize,
            _ => 0,
        };
        header.tag_ = None;
        Ok(OpStep::Done {
            value: len,
            consumed,
        })
    }
}

impl Default for MpDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatDecode for MpDecoder {
    fn struct_header(&mut self, input: &[u8]) -> Result<OpStep<StructHeader>, DecodeError> {
        let Some(&tag) = input.first() else {
            return Ok(OpStep::NeedMore {
                consumed: 0,
                hint: 1,
            });
        };
        match tag {
            0x80..=0x8f => {
                self.mode_ = StructMode::Named;
                self.struct_len_ = (tag & 0x0f) as usize;
            }
            0x90..=0x9f => {
                self.mode_ = StructMode::Positional;
                self.struct_len_ = (tag & 0x0f) as usize;
            }
            _ => return Err(DecodeError::new("expected a MessagePack map or array")),
        }
        Ok(OpStep::Done {
            value: StructHeader {
                mode: self.mode_,
                len: self.struct_len_,
            },
            consumed: 1,
        })
    }

    fn field_header(
        &mut self,
        input: &[u8],
        name: &mut FieldNameBuf,
    ) -> Result<OpStep<FieldHeader>, DecodeError> {
        if self.mode_ == StructMode::Positional {
            return Ok(OpStep::Done {
                value: FieldHeader::Positional,
                consumed: 0,
            });
        }
        let mut consumed = 0usize;
        if self.field_header_.tag_.is_none() {
            let Some(&tag) = input.first() else {
                return Ok(OpStep::NeedMore {
                    consumed: 0,
                    hint: 1,
                });
            };
            consumed = 1;
            if !matches!(tag, 0xa0..=0xbf | 0xd9..=0xdb) {
                return Err(DecodeError::new("expected a field name string"));
            }
            name.clear_();
            self.field_remaining_ = (tag & 0x1f) as usize;
            self.field_header_.tag_ = Some(tag);
            self.field_header_.length_ = 0;
        }
        while self.field_remaining_ > 0 {
            let Some(&byte) = input.get(consumed) else {
                return Ok(OpStep::NeedMore {
                    consumed,
                    hint: self.field_remaining_,
                });
            };
            name.push_(byte)?;
            self.field_remaining_ -= 1;
            consumed += 1;
        }
        self.field_header_.tag_ = None;
        Ok(OpStep::Done {
            value: FieldHeader::Named,
            consumed,
        })
    }

    fn u64(&mut self, input: &[u8]) -> Result<OpStep<u64>, DecodeError> {
        let mut consumed = 0usize;
        if self.number_.tag_.is_none() {
            let Some(&tag) = input.first() else {
                return Ok(OpStep::NeedMore {
                    consumed: 0,
                    hint: 1,
                });
            };
            consumed = 1;
            match tag {
                0x00..=0x7f => {
                    return Ok(OpStep::Done {
                        value: u64::from(tag),
                        consumed,
                    })
                }
                0xcc..=0xcf => {
                    self.number_.tag_ = Some(tag);
                    self.number_.length_ = match tag {
                        0xcc => 1,
                        0xcd => 2,
                        0xce => 4,
                        _ => 8,
                    };
                    self.number_.position_ = 0;
                }
                _ => return Err(DecodeError::new("expected a MessagePack unsigned integer")),
            }
        }
        while self.number_.position_ < self.number_.length_ {
            let Some(&byte) = input.get(consumed) else {
                return Ok(OpStep::NeedMore {
                    consumed,
                    hint: self.number_.length_ - self.number_.position_,
                });
            };
            self.number_.buffer_[self.number_.position_] = byte;
            self.number_.position_ += 1;
            consumed += 1;
        }
        let value = match self.number_.tag_.unwrap_or(0) {
            0xcc => u64::from(self.number_.buffer_[0]),
            0xcd => u64::from(u16::from_be_bytes([
                self.number_.buffer_[0],
                self.number_.buffer_[1],
            ])),
            0xce => u64::from(u32::from_be_bytes([
                self.number_.buffer_[0],
                self.number_.buffer_[1],
                self.number_.buffer_[2],
                self.number_.buffer_[3],
            ])),
            0xcf => u64::from_be_bytes(self.number_.buffer_),
            _ => 0,
        };
        self.number_.tag_ = None;
        Ok(OpStep::Done { value, consumed })
    }

    fn str_header(&mut self, input: &[u8]) -> Result<OpStep<usize>, DecodeError> {
        let step = Self::read_header_(&mut self.string_header_, input)?;
        if let OpStep::Done { value, .. } = step {
            self.string_remaining_ = value;
        }
        Ok(step)
    }

    fn str_chunk<'i>(&mut self, input: &'i [u8]) -> Result<OpStep<&'i [u8]>, DecodeError> {
        if self.string_remaining_ == 0 {
            return Ok(OpStep::Done {
                value: &[],
                consumed: 0,
            });
        }
        if input.is_empty() {
            return Ok(OpStep::NeedMore {
                consumed: 0,
                hint: self.string_remaining_,
            });
        }
        let count = input.len().min(self.string_remaining_);
        self.string_remaining_ -= count;
        Ok(OpStep::Done {
            value: &input[..count],
            consumed: count,
        })
    }

    fn seq_header(&mut self, input: &[u8]) -> Result<OpStep<usize>, DecodeError> {
        let Some(&tag) = input.first() else {
            return Ok(OpStep::NeedMore {
                consumed: 0,
                hint: 1,
            });
        };
        if !matches!(tag, 0x90..=0x9f) {
            return Err(DecodeError::new("expected a MessagePack array"));
        }
        Ok(OpStep::Done {
            value: (tag & 0x0f) as usize,
            consumed: 1,
        })
    }

    fn end_struct(&mut self, _input: &[u8]) -> Result<OpStep<()>, DecodeError> {
        Ok(OpStep::Done {
            value: (),
            consumed: 0,
        })
    }
}

//-- ---- User 解码状态机 ------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserDecodeStage {
    StructHeader,
    Field,
    Id,
    NameHeader,
    NameBody,
    TagsHeader,
    Tags,
    EndStruct,
    Done,
}

/// `User` 解码状态机：字段阶段 + 目标值构造；不保存输入字节流。
pub struct UserDecodeState {
    stage_: UserDecodeStage,
    mode_: StructMode,
    field_index_: usize,
    id_: Option<u64>,
    name_: String,
    name_remaining_: usize,
    tags_: Vec<u32>,
    array_len_: usize,
    tag_index_: usize,
}

impl UserDecodeState {
    /// 创建状态机。
    pub fn new() -> Self {
        Self {
            stage_: UserDecodeStage::StructHeader,
            mode_: StructMode::Positional,
            field_index_: 0,
            id_: None,
            name_: String::new(),
            name_remaining_: 0,
            tags_: Vec::new(),
            array_len_: 0,
            tag_index_: 0,
        }
    }

    fn next_field_(&mut self) {
        self.field_index_ += 1;
        if self.field_index_ >= 3 {
            self.stage_ = UserDecodeStage::EndStruct;
        } else if self.mode_ == StructMode::Named {
            self.stage_ = UserDecodeStage::Field;
        } else {
            self.stage_ = match self.field_index_ {
                0 => UserDecodeStage::Id,
                1 => UserDecodeStage::NameHeader,
                _ => UserDecodeStage::TagsHeader,
            };
        }
    }

    fn route_field_(&mut self, name: &str) -> Result<(), DecodeError> {
        let index = match name {
            "id" => 0,
            "name" => 1,
            "tags" => 2,
            _ => return Err(DecodeError::new(format_args!("unknown field: {name:?}"))),
        };
        self.field_index_ = index;
        self.stage_ = match index {
            0 => UserDecodeStage::Id,
            1 => UserDecodeStage::NameHeader,
            _ => UserDecodeStage::TagsHeader,
        };
        Ok(())
    }
}

impl Default for UserDecodeState {
    fn default() -> Self {
        Self::new()
    }
}

impl DecodeState for UserDecodeState {
    type Output = User;

    fn step<F: FormatDecode>(
        &mut self,
        context: &mut DecodeCtx<'_, F>,
        input: &[u8],
    ) -> Result<DecodeStep, DecodeError> {
        let mut consumed = 0usize;
        loop {
            match self.stage_ {
                UserDecodeStage::StructHeader => {
                    match context.struct_header(&input[consumed..])? {
                        OpStep::Done { value, consumed: n } => {
                            consumed += n;
                            self.mode_ = value.mode;
                            if value.len != 3 {
                                return Err(DecodeError::new("expected 3 fields"));
                            }
                            self.field_index_ = 0;
                            self.stage_ = UserDecodeStage::Field;
                        }
                        OpStep::NeedMore { consumed: n, hint } => {
                            return Ok(DecodeStep::NeedMore {
                                consumed: consumed + n,
                                hint,
                            })
                        }
                    }
                }
                UserDecodeStage::Field => match self.mode_ {
                    StructMode::Named => match context.field_header(&input[consumed..])? {
                        OpStep::Done { consumed: n, .. } => {
                            consumed += n;
                            let name = context.field_name()?;
                            self.route_field_(name)?;
                        }
                        OpStep::NeedMore { consumed: n, hint } => {
                            return Ok(DecodeStep::NeedMore {
                                consumed: consumed + n,
                                hint,
                            })
                        }
                    },
                    StructMode::Positional => {
                        if self.field_index_ >= 3 {
                            self.stage_ = UserDecodeStage::EndStruct;
                        } else {
                            self.route_field_(match self.field_index_ {
                                0 => "id",
                                1 => "name",
                                _ => "tags",
                            })?;
                        }
                    }
                },
                UserDecodeStage::Id => match context.u64(&input[consumed..])? {
                    OpStep::Done { value, consumed: n } => {
                        consumed += n;
                        self.id_ = Some(value);
                        self.next_field_();
                    }
                    OpStep::NeedMore { consumed: n, hint } => {
                        return Ok(DecodeStep::NeedMore {
                            consumed: consumed + n,
                            hint,
                        })
                    }
                },
                UserDecodeStage::NameHeader => match context.str_header(&input[consumed..])? {
                    OpStep::Done { value, consumed: n } => {
                        consumed += n;
                        self.name_.clear();
                        self.name_remaining_ = value;
                        self.stage_ = UserDecodeStage::NameBody;
                        if value == 0 {
                            self.next_field_();
                        }
                    }
                    OpStep::NeedMore { consumed: n, hint } => {
                        return Ok(DecodeStep::NeedMore {
                            consumed: consumed + n,
                            hint,
                        })
                    }
                },
                UserDecodeStage::NameBody => match context.str_chunk(&input[consumed..])? {
                    OpStep::Done { value, consumed: n } => {
                        consumed += n;
                        let text = std::str::from_utf8(value)
                            .map_err(|error| DecodeError::new(format_args!("invalid UTF-8: {error}")))?;
                        self.name_.push_str(text);
                        self.name_remaining_ -= value.len();
                        if self.name_remaining_ == 0 {
                            self.next_field_();
                        }
                    }
                    OpStep::NeedMore { consumed: n, hint } => {
                        return Ok(DecodeStep::NeedMore {
                            consumed: consumed + n,
                            hint,
                        })
                    }
                },
                UserDecodeStage::TagsHeader => match context.seq_header(&input[consumed..])? {
                    OpStep::Done { value, consumed: n } => {
                        consumed += n;
                        self.array_len_ = value;
                        self.tag_index_ = 0;
                        self.stage_ = if value == 0 {
                            UserDecodeStage::EndStruct
                        } else {
                            UserDecodeStage::Tags
                        };
                        if value == 0 {
                            self.field_index_ = 3;
                        }
                    }
                    OpStep::NeedMore { consumed: n, hint } => {
                        return Ok(DecodeStep::NeedMore {
                            consumed: consumed + n,
                            hint,
                        })
                    }
                },
                UserDecodeStage::Tags => {
                    if self.tag_index_ >= self.array_len_ {
                        self.stage_ = UserDecodeStage::EndStruct;
                        continue;
                    }
                    match context.u64(&input[consumed..])? {
                        OpStep::Done { value, consumed: n } => {
                            consumed += n;
                            self.tags_.push(value as u32);
                            self.tag_index_ += 1;
                            if self.tag_index_ >= self.array_len_ {
                                self.field_index_ = 3;
                                self.stage_ = UserDecodeStage::EndStruct;
                            }
                        }
                        OpStep::NeedMore { consumed: n, hint } => {
                            return Ok(DecodeStep::NeedMore {
                                consumed: consumed + n,
                                hint,
                            })
                        }
                    }
                }
                UserDecodeStage::EndStruct => match context.end_struct(&input[consumed..])? {
                    OpStep::Done { consumed: n, .. } => {
                        consumed += n;
                        self.stage_ = UserDecodeStage::Done;
                    }
                    OpStep::NeedMore { consumed: n, hint } => {
                        return Ok(DecodeStep::NeedMore {
                            consumed: consumed + n,
                            hint,
                        })
                    }
                },
                UserDecodeStage::Done => return Ok(DecodeStep::Done { consumed }),
            }
        }
    }

    fn finish<F: FormatDecode>(
        self,
        _context: &mut DecodeCtx<'_, F>,
    ) -> Result<Self::Output, DecodeError> {
        Ok(User {
            id: self.id_.ok_or_else(|| DecodeError::new("missing id"))?,
            name: self.name_,
            tags: self.tags_,
        })
    }
}

//-- ---- 同步驱动 -------------------------------------------------------------

/// 用 `std::io::Read` 驱动解码状态机；`chunk` 是每次喂入的输入片段大小。
///
/// # Errors
///
/// 状态机错误、格式错误或底层读取失败时返回错误。
pub fn decode_sync<D, F, R>(
    mut state: D,
    context: &mut DecodeCtx<'_, F>,
    reader: &mut R,
    chunk: usize,
) -> Result<D::Output, DecodeError>
where
    D: DecodeState,
    F: FormatDecode,
    R: Read,
{
    let mut input = Vec::new();
    let mut buffer = vec![0u8; chunk.max(1)];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| DecodeError::new(format_args!("std::io read: {error}")))?;
        if read == 0 {
            return Err(DecodeError::new("unexpected end of input"));
        }
        input.extend_from_slice(&buffer[..read]);
        match state.step(context, &input)? {
            DecodeStep::Done { consumed } => {
                input.drain(..consumed);
                return state.finish(context);
            }
            DecodeStep::NeedMore { consumed, .. } => {
                input.drain(..consumed);
            }
        }
    }
}
