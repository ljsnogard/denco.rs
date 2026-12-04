//! JSON 消息层产品机的真实字节集成测试（1 字节窗口 + 真实异步）。
//!
//! 手写 `MessageParser` / `MessageGen`（A 风格组合：父机以 `Option<KindParser>` /
//! `Option<KindGen<'v>>` 持有 enum 子机），覆盖：
//!
//! * `Message`（对象，字段 key 按 `Name` 匹配）含 `id` / `title` / 未知长度
//!   数组 `tags`（`NeedElemOrEnd`）/ `kind`（enum 2 元数组
//!   `["VariantName", payload]`）；
//! * 1 字节输出窗口的同步编码 + 1 字节输入窗口的同步解码（`BufReader`）；
//! * 真实异步 `abs_buff` 驱动（1 字节 demand），字节与输出和同步完全一致；
//! * wire 逐字节断言（紧凑 JSON、字符串转义）、错误用例（未知字段名、未知
//!   variant、缺字段、语法错误、截断）。
//!
//! 测试文件允许 `std` 与异步写侧的 `MaybeUninit` unsafe（沿用基线 driver，
//! 注释说明来源）。

use core::{fmt, mem::MaybeUninit, ops::DerefMut, ptr::slice_from_raw_parts_mut};
use std::{
    alloc::Global,
    io::{BufRead, BufReader},
    vec::Vec,
};

use abs_buff::{
    Demand, SliceBuffRead, SliceBuffWrite, TrBuffRead, TrBuffTryRead, TrBuffTryWrite, TrBuffWrite,
    buffer::{TrSegmMut, TrSegmRef},
    error::TrTaggedError,
};
use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine},
    message::{
        DecodeAction, EncodeAck, EncodeAction, FieldKey, FieldRef, TagWidth, TokenEvent, TokenKind,
        TrMessageDecoder, TrMessageEncoder, TrMessageError, ValueRef,
    },
};
use abs_str::String as AbsString;
use json_denco::{
    JsonDecodeKind, JsonEncodeError,
    message::{
        JsonDecodeState, JsonEncodeState, JsonFormatConfig, JsonMessageDecodeError,
        JsonMessageDecodeKind, JsonMessageDecoder, JsonMessageEncoder,
    },
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// schema 常量
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Message` 的字段个数。
const MESSAGE_FIELD_COUNT: usize = 4usize;
/// `Message` 字段名（声明顺序；JSON 只用 name）。
const MESSAGE_FIELD_NAMES: [&str; MESSAGE_FIELD_COUNT] = ["id", "title", "tags", "kind"];
/// `Message` 字段 tag（JSON 忽略，填 0）。
const MESSAGE_FIELD_TAGS: [u32; MESSAGE_FIELD_COUNT] = [0u32; MESSAGE_FIELD_COUNT];
/// `Kind` union 的固定 arity。
const KIND_UNION_ARITY: usize = 2usize;
/// `Kind` variant 名（声明顺序）。
const KIND_VARIANT_NAMES: [&str; KIND_UNION_ARITY] = ["Unit", "Num"];
/// JSON 忽略 tag/width，用固定占位值。
const JSON_TAG_WIDTH: TagWidth = TagWidth::U16;
/// `Kind::Unit` 的 variant 名（常量模式匹配用）。
const KIND_UNIT_NAME: &str = KIND_VARIANT_NAMES[0];
/// `Kind::Num` 的 variant 名（常量模式匹配用）。
const KIND_NUM_NAME: &str = KIND_VARIANT_NAMES[1];

/// 构造 `Message` 第 `index` 个字段的编码侧身份（JSON 只用 name）。
fn message_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index,
        name: MESSAGE_FIELD_NAMES[index],
        tag: MESSAGE_FIELD_TAGS[index],
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用户类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 集成测试用户类型：含数字、字符串、未知长度数组与 enum 字段。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Message {
    id_: u64,
    title_: AbsString<Global>,
    tags_: Vec<AbsString<Global>>,
    kind_: Kind,
}

/// 集成测试 enum：unit / newtype 两个 variant（JSON 统一写成 2 元数组）。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Unit,
    Num(u64),
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码：Kind 子机 + Message 父机
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Kind` 解码子机状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindDecodeState {
    Start,
    Variant,
    UnitValue,
    NumValue,
    UnionEnd,
    Done,
}

/// `Kind` 解码子机（JSON enum = 固定 arity 2 的数组）。
#[derive(Debug)]
struct KindParser {
    state_: KindDecodeState,
    output_: Option<Kind>,
}

impl KindParser {
    fn new_() -> Self {
        KindParser {
            state_: KindDecodeState::Start,
            output_: None,
        }
    }
}

impl TrMessageDecoder for KindParser {
    type Output = Kind;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (KindDecodeState::Start, TokenEvent::SeqBegin { count }) => {
                if let Some(count) = count
                    && count != KIND_UNION_ARITY
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = KindDecodeState::Variant;
                Ok(DecodeAction::NeedVariantTag {
                    tag_width: Self::TAG_WIDTH,
                })
            }
            (KindDecodeState::Variant, TokenEvent::VariantName(KIND_UNIT_NAME)) => {
                self.state_ = KindDecodeState::UnitValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::Unit,
                })
            }
            (KindDecodeState::Variant, TokenEvent::VariantName(KIND_NUM_NAME)) => {
                self.state_ = KindDecodeState::NumValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (KindDecodeState::Variant, TokenEvent::VariantName(_)) => {
                Err(TrMessageError::UnknownVariant)
            }
            (
                KindDecodeState::UnitValue,
                TokenEvent::Value {
                    kind: TokenKind::Unit,
                    value: ValueRef::Null,
                },
            ) => {
                self.output_ = Some(Kind::Unit);
                self.state_ = KindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (
                KindDecodeState::NumValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.output_ = Some(Kind::Num(value));
                self.state_ = KindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (KindDecodeState::UnionEnd, TokenEvent::SeqEnd) => {
                self.state_ = KindDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Kind, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `Message` 解码父机状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageDecodeState {
    Start,
    Fields,
    IdValue,
    TitleValue,
    TagsBegin,
    TagsElem,
    KindActive,
    Done,
}

/// `Message` 解码父机：字段 key 按 `Name` 匹配，`kind` 委托 enum 子机。
#[derive(Debug)]
struct MessageParser {
    state_: MessageDecodeState,
    seen_: [bool; MESSAGE_FIELD_COUNT],
    id_: Option<u64>,
    title_: Option<AbsString<Global>>,
    tags_: Vec<AbsString<Global>>,
    kind_parser_: Option<KindParser>,
    kind_value_: Option<Kind>,
    output_: Option<Message>,
}

impl MessageParser {
    fn new_() -> Self {
        MessageParser {
            state_: MessageDecodeState::Start,
            seen_: [false; MESSAGE_FIELD_COUNT],
            id_: None,
            title_: None,
            tags_: Vec::new(),
            kind_parser_: None,
            kind_value_: None,
            output_: None,
        }
    }

    /// 字段值完成后的公共收尾：回到 `NeedFieldOrEnd`。
    fn after_value_(&mut self) -> DecodeAction {
        self.state_ = MessageDecodeState::Fields;
        DecodeAction::NeedFieldOrEnd
    }

    /// 按字段名匹配字段下标。
    fn field_index_(name: &str) -> Option<usize> {
        MESSAGE_FIELD_NAMES
            .iter()
            .position(|candidate| *candidate == name)
    }

    /// 按字段下标进入对应值状态。
    fn enter_field_(&mut self, index: usize) -> DecodeAction {
        match index {
            0usize => {
                self.state_ = MessageDecodeState::IdValue;
                DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                }
            }
            1usize => {
                self.state_ = MessageDecodeState::TitleValue;
                DecodeAction::NeedValue {
                    kind: TokenKind::String,
                }
            }
            2usize => {
                self.state_ = MessageDecodeState::TagsBegin;
                DecodeAction::NeedSeqBegin
            }
            _ => {
                // A 风格组合：创建 enum 子机并交回它的首个动作。
                let child = KindParser::new_();
                let action = child.start();
                self.kind_parser_ = Some(child);
                self.state_ = MessageDecodeState::KindActive;
                action
            }
        }
    }
}

impl TrMessageDecoder for MessageParser {
    type Output = Message;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (MessageDecodeState::Start, TokenEvent::StructBegin { count }) => {
                if let Some(count) = count
                    && count != MESSAGE_FIELD_COUNT
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = MessageDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (MessageDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Name(name))) => {
                let Some(index) = Self::field_index_(name) else {
                    return Err(TrMessageError::UnknownField);
                };
                if self.seen_[index] {
                    return Err(TrMessageError::DuplicateField);
                }
                self.seen_[index] = true;
                Ok(self.enter_field_(index))
            }
            (
                MessageDecodeState::IdValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                Ok(self.after_value_())
            }
            (MessageDecodeState::IdValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (
                MessageDecodeState::TitleValue,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
            ) => {
                self.title_ = Some(AbsString::from_str_in(text, Global));
                Ok(self.after_value_())
            }
            (MessageDecodeState::TitleValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (MessageDecodeState::TagsBegin, TokenEvent::SeqBegin { count: _ }) => {
                self.state_ = MessageDecodeState::TagsElem;
                Ok(DecodeAction::NeedElemOrEnd {
                    kind: TokenKind::String,
                })
            }
            (
                MessageDecodeState::TagsElem,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
            ) => {
                self.tags_.push(AbsString::from_str_in(text, Global));
                Ok(DecodeAction::NeedElemOrEnd {
                    kind: TokenKind::String,
                })
            }
            (MessageDecodeState::TagsElem, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (MessageDecodeState::TagsElem, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            (MessageDecodeState::KindActive, event) => {
                // 子机 Done 是内部信号：父机拦截并 finish() 取回 Output。
                let child = self
                    .kind_parser_
                    .as_mut()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let action = child.on_event(event)?;
                if action != DecodeAction::Done {
                    return Ok(action);
                }
                let child = self
                    .kind_parser_
                    .take()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let kind = child.finish().map_err(|_| TrMessageError::MissingField)?;
                self.kind_value_ = Some(kind);
                Ok(self.after_value_())
            }
            (MessageDecodeState::Fields, TokenEvent::StructEnd) => {
                if !self.seen_.iter().all(|seen| *seen) {
                    return Err(TrMessageError::MissingField);
                }
                let id = self.id_.take().ok_or(TrMessageError::MissingField)?;
                let title = self.title_.take().ok_or(TrMessageError::MissingField)?;
                let tags = core::mem::take(&mut self.tags_);
                let kind = self
                    .kind_value_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Message {
                    id_: id,
                    title_: title,
                    tags_: tags,
                    kind_: kind,
                });
                self.state_ = MessageDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Message, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码：Kind 子机 + Message 父机
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Kind` 编码子机状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindEncodeState {
    Start,
    Variant,
    UnitValue,
    NumValue,
    UnionEnd,
    Done,
}

/// `Kind` 编码子机：JSON enum = `["VariantName", payload]`。
struct KindGen<'v> {
    value_: &'v Kind,
    state_: KindEncodeState,
}

impl<'v> KindGen<'v> {
    fn new_(value: &'v Kind) -> Self {
        KindGen {
            value_: value,
            state_: KindEncodeState::Start,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for KindGen<'v> {
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            KindEncodeState::Start => EncodeAction::WriteSeqBegin {
                count: KIND_UNION_ARITY,
            },
            KindEncodeState::Variant => {
                let index = match self.value_ {
                    Kind::Unit => 0usize,
                    Kind::Num(_) => 1usize,
                };
                EncodeAction::WriteVariantTag {
                    tag: index as u32,
                    width: JSON_TAG_WIDTH,
                    name: KIND_VARIANT_NAMES[index],
                }
            }
            KindEncodeState::UnitValue => EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            },
            KindEncodeState::NumValue => match self.value_ {
                Kind::Num(value) => EncodeAction::WriteValue {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(*value),
                },
                Kind::Unit => EncodeAction::WriteValue {
                    kind: TokenKind::Unit,
                    value: ValueRef::Null,
                },
            },
            KindEncodeState::UnionEnd => EncodeAction::WriteSeqEnd,
            KindEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (KindEncodeState::Start, EncodeAck::SeqBegin) => {
                self.state_ = KindEncodeState::Variant;
            }
            (KindEncodeState::Variant, EncodeAck::VariantTag) => {
                self.state_ = match self.value_ {
                    Kind::Unit => KindEncodeState::UnitValue,
                    Kind::Num(_) => KindEncodeState::NumValue,
                };
            }
            (KindEncodeState::UnitValue, EncodeAck::Value) => {
                self.state_ = KindEncodeState::UnionEnd;
            }
            (KindEncodeState::NumValue, EncodeAck::Value) => {
                self.state_ = KindEncodeState::UnionEnd;
            }
            (KindEncodeState::UnionEnd, EncodeAck::SeqEnd) => {
                self.state_ = KindEncodeState::Done;
            }
            _ => {}
        }
    }
}

/// `Message` 编码父机状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageEncodeState {
    Start,
    Fields,
    TagsBegin,
    TagsElem,
    TagsEnd,
    KindActive,
    KindEnd,
    End,
    Done,
}

/// `Message` 编码父机：`tags` 是未知长度 seq、`kind` 委托子机。
struct MessageGen<'v> {
    value_: &'v Message,
    state_: MessageEncodeState,
    cursor_: usize,
    tags_index_: usize,
    kind_gen_: Option<KindGen<'v>>,
}

impl<'v> MessageGen<'v> {
    fn new_(value: &'v Message) -> Self {
        MessageGen {
            value_: value,
            state_: MessageEncodeState::Start,
            cursor_: 0usize,
            tags_index_: 0usize,
            kind_gen_: None,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for MessageGen<'v> {
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v Message = self.value_;
        match self.state_ {
            MessageEncodeState::Start => EncodeAction::WriteStructBegin {
                count: MESSAGE_FIELD_COUNT,
                key_width: Self::TAG_WIDTH,
            },
            MessageEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: message_field_ref_(0usize),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value.id_),
                },
                1usize => EncodeAction::WriteField {
                    field: message_field_ref_(1usize),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::String,
                    value: ValueRef::String(&value.title_),
                },
                2usize => EncodeAction::WriteFieldBegin {
                    field: message_field_ref_(2usize),
                    key_width: Self::TAG_WIDTH,
                },
                3usize => EncodeAction::WriteFieldBegin {
                    field: message_field_ref_(3usize),
                    key_width: Self::TAG_WIDTH,
                },
                _ => {
                    self.state_ = MessageEncodeState::End;
                    EncodeAction::WriteStructEnd
                }
            },
            MessageEncodeState::TagsBegin => EncodeAction::WriteSeqBegin {
                count: value.tags_.len(),
            },
            MessageEncodeState::TagsElem => {
                if self.tags_index_ < value.tags_.len() {
                    EncodeAction::WriteValue {
                        kind: TokenKind::String,
                        value: ValueRef::String(&value.tags_[self.tags_index_]),
                    }
                } else {
                    self.state_ = MessageEncodeState::TagsEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            MessageEncodeState::TagsEnd => EncodeAction::WriteFieldEnd,
            MessageEncodeState::KindActive => {
                // 委托 enum 子机；子机 Done 时父机发字段收尾。
                let action = match self.kind_gen_.as_mut() {
                    Some(child) => child.next(),
                    None => return EncodeAction::Done,
                };
                if action != EncodeAction::Done {
                    action
                } else {
                    self.state_ = MessageEncodeState::KindEnd;
                    EncodeAction::WriteFieldEnd
                }
            }
            MessageEncodeState::KindEnd => EncodeAction::WriteFieldEnd,
            MessageEncodeState::End => EncodeAction::WriteStructEnd,
            MessageEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (MessageEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = MessageEncodeState::Fields;
            }
            (MessageEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (MessageEncodeState::Fields, EncodeAck::FieldBegin) => match self.cursor_ {
                2usize => {
                    self.state_ = MessageEncodeState::TagsBegin;
                }
                3usize => {
                    let value: &'v Message = self.value_;
                    self.kind_gen_ = Some(KindGen::new_(&value.kind_));
                    self.state_ = MessageEncodeState::KindActive;
                }
                _ => {}
            },
            (MessageEncodeState::TagsBegin, EncodeAck::SeqBegin) => {
                self.tags_index_ = 0usize;
                self.state_ = MessageEncodeState::TagsElem;
            }
            (MessageEncodeState::TagsElem, EncodeAck::Value) => {
                self.tags_index_ += 1usize;
            }
            (MessageEncodeState::TagsEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = 3usize;
                self.state_ = MessageEncodeState::Fields;
            }
            (MessageEncodeState::KindActive, ack) => {
                if let Some(child) = self.kind_gen_.as_mut() {
                    child.ack(ack);
                }
            }
            (MessageEncodeState::KindEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = MESSAGE_FIELD_COUNT;
                self.state_ = MessageEncodeState::Fields;
            }
            (MessageEncodeState::End, EncodeAck::StructEnd) => {
                self.state_ = MessageEncodeState::Done;
            }
            _ => {}
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 同步 / 异步驱动（自包含；异步写侧沿用基线 MaybeUninit 契约）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 解码驱动错误（测试本地）。
#[derive(Debug)]
enum DecodeFailure {
    Machine(JsonMessageDecodeError),
    /// 设备错误：测试只把它转成 `expect` 的 Debug 输出，字段本身不再单独读取。
    Io(#[allow(dead_code)] std::io::Error),
    Contract,
}

/// 紧凑 JSON 的默认配置（本文件测试统一使用）。
fn compact_config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

/// 1 字节输出窗口同步编码。
fn encode_sync_bytes_(
    message: &Message,
    config: &JsonFormatConfig,
) -> Result<Vec<u8>, JsonEncodeError> {
    let mut generator = MessageGen::new_(message);
    let mut state = JsonEncodeState::new();
    let mut machine = JsonMessageEncoder::new(&mut generator, &mut state, config);
    let mut out = Vec::new();
    let mut window = [0u8; 1usize];
    loop {
        match machine.feed(&mut window) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                out.extend_from_slice(&window[..written]);
            }
            Ok(EncodeMachineStatus::Success { written, .. }) => {
                out.extend_from_slice(&window[..written]);
                return Ok(out);
            }
            Err(error) => return Err(error),
        }
    }
}

/// 1 字节输入窗口同步解码（`BufReader` capacity = 1）。
///
/// EOF 视为 token 层截断：按驱动语义合成
/// `JsonMessageDecodeKind::Token(UnexpectedEof)`，偏移为已消费字节数。
fn decode_sync_bytes_(bytes: &[u8], config: &JsonFormatConfig) -> Result<Message, DecodeFailure> {
    let mut parser = MessageParser::new_();
    let mut state = JsonDecodeState::new();
    let mut reader = BufReader::with_capacity(1usize, bytes);
    let mut consumed = 0usize;
    let outcome: Result<(), DecodeFailure> = {
        let mut machine = JsonMessageDecoder::new(&mut parser, &mut state, config);
        loop {
            let window = reader.fill_buf().map_err(DecodeFailure::Io)?;
            if window.is_empty() {
                break Err(DecodeFailure::Machine(JsonMessageDecodeError::new(
                    JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof),
                    0usize,
                    consumed,
                )));
            }
            match machine.feed(window) {
                Ok(DecodeMachineStatus::Progress { read, .. }) => {
                    if read > window.len() {
                        break Err(DecodeFailure::Contract);
                    }
                    reader.consume(read);
                    consumed += read;
                    if read == 0usize {
                        break Err(DecodeFailure::Contract);
                    }
                }
                Ok(DecodeMachineStatus::Success { read, .. }) => {
                    if read > window.len() {
                        break Err(DecodeFailure::Contract);
                    }
                    reader.consume(read);
                    break Ok(());
                }
                Err(error) => {
                    let read = error.read();
                    if read > window.len() {
                        break Err(DecodeFailure::Contract);
                    }
                    reader.consume(read);
                    break Err(DecodeFailure::Machine(error));
                }
            }
        }
    };
    outcome?;
    parser.finish().map_err(|_| DecodeFailure::Contract)
}

/// 真实异步编码（1 字节 demand 的 `SliceBuffWrite`）。
fn encode_async_bytes_(message: &Message, config: &JsonFormatConfig) -> Result<Vec<u8>, String> {
    let mut generator = MessageGen::new_(message);
    let mut state = JsonEncodeState::new();
    let mut buf = [0u8; 512usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(encode_async_machine_(
        &mut generator,
        &mut state,
        config,
        &mut writer,
        NonCancellableToken::new(),
    ))?;
    Ok(buf[..sum].to_vec())
}

/// 真实异步解码（1 字节 demand 的 `SliceBuffRead`）。
fn decode_async_bytes_(bytes: &[u8], config: &JsonFormatConfig) -> Result<Message, String> {
    let mut parser = MessageParser::new_();
    let mut state = JsonDecodeState::new();
    let mut reader = SliceBuffRead::new(bytes);
    block_on_(decode_async_machine_(
        &mut parser,
        &mut state,
        config,
        &mut reader,
        NonCancellableToken::new(),
    ))?;
    parser.finish().map_err(|_| String::from("协议未完成"))
}

async fn encode_async_machine_<'v, W, C>(
    generator: &mut MessageGen<'v>,
    state: &mut JsonEncodeState<'v>,
    config: &JsonFormatConfig,
    writer: &mut W,
    cancel: C,
) -> Result<usize, String>
where
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
    <W as TrBuffTryWrite<u8>>::Err: fmt::Display,
{
    let mut machine = JsonMessageEncoder::new(generator, state, config);
    let mut st = machine
        .status()
        .map_err(|error| format!("编码状态机错误：{error}"))?;
    loop {
        if let Some(needed) = st.needed_count() {
            let cap = match needed {
                0usize => 1usize,
                needed => needed.min(1usize),
            };
            let demand = Demand::no_more_than(cap);
            let mut x = writer
                .write_async(&demand)
                .may_cancel_with(cancel.child_token())
                .await;
            if let Some(segm) = x.as_mut().pick_left() {
                'segm_loop: while let Some(dst_segm) = segm.first_segm_mut() {
                    let mut buff = dst_segm.into_manual_commit();
                    // 沿用基线 driver 的异步编码写入方式：输出缓冲是
                    // `MaybeUninit<u8>`，状态机按「写入后立即提交有效前缀」的契约
                    // 填充，因此这里把未初始化区视作可写字节切片。该 unsafe 块
                    // 来自基线 driver，不是本次新增。
                    let tx = unsafe {
                        let p = &mut buff.deref_mut()[0] as *mut MaybeUninit<u8> as *mut u8;
                        &mut *slice_from_raw_parts_mut(p, buff.len())
                    };
                    match machine.feed(tx) {
                        Ok(next) => {
                            st = next;
                            let _ = unsafe { buff.commit_unchecked(st.written_count()) };
                            if st.total_consumed().is_some() {
                                break 'segm_loop;
                            }
                        }
                        Err(error) => {
                            let written = error.written();
                            if written > buff.len() {
                                let _ = unsafe { buff.commit_unchecked(0usize) };
                                return Err(String::from("异步编码窗口契约失败"));
                            }
                            let _ = unsafe { buff.commit_unchecked(written) };
                            return Err(format!("异步编码失败：{error}"));
                        }
                    }
                }
            }
            if let Some(error) = x.pick_right()
                && error.err_tag().should_terminate()
            {
                return Err(format!("异步编码设备错误：{error:?}"));
            }
        }
        if let Some(consumed) = st.total_consumed() {
            return Ok(consumed);
        }
    }
}

async fn decode_async_machine_<R, C>(
    parser: &mut MessageParser,
    state: &mut JsonDecodeState,
    config: &JsonFormatConfig,
    reader: &mut R,
    cancel: C,
) -> Result<(), String>
where
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
    <R as TrBuffTryRead<u8>>::Err: fmt::Display,
{
    let mut machine = JsonMessageDecoder::new(parser, state, config);
    let mut st = machine
        .status()
        .map_err(|error| format!("解码状态机错误：{error}"))?;
    'drive: loop {
        if matches!(st, DecodeMachineStatus::Success { .. }) {
            return Ok(());
        }
        let demand = Demand::no_more_than(1usize);
        let mut x = reader
            .read_async(&demand)
            .may_cancel_with(cancel.child_token())
            .await;
        if let Some(segm) = x.as_mut().pick_left() {
            let mut fed = 0usize;
            let mut consumed = 0usize;
            while let Some(piece) = segm.first_segm_ref() {
                let manual = piece.into_manual_commit();
                let piece_len = manual.len();
                match machine.feed(&manual[..]) {
                    Ok(next) => {
                        st = next;
                        let read = st.read_count();
                        if read > piece_len {
                            let _ = manual.commit(0usize);
                            break 'drive Err(String::from("异步解码窗口契约失败"));
                        }
                        let _ = manual.commit(read);
                        fed += piece_len;
                        consumed += read;
                        if !matches!(st, DecodeMachineStatus::Progress { .. }) {
                            break;
                        }
                    }
                    Err(error) => {
                        let read = error.read();
                        if read > piece_len {
                            let _ = manual.commit(0usize);
                            break 'drive Err(String::from("异步解码窗口契约失败"));
                        }
                        let _ = manual.commit(read);
                        break 'drive Err(format!("异步解码失败：{error}"));
                    }
                }
            }
            if fed > 0usize
                && consumed == 0usize
                && matches!(st, DecodeMachineStatus::Progress { .. })
            {
                break 'drive Err(String::from("异步解码窗口契约失败"));
            }
        }
        if let Some(error) = x.pick_right()
            && error.err_tag().should_terminate()
            && matches!(st, DecodeMachineStatus::Progress { .. })
        {
            break 'drive Err(format!("异步解码设备错误：{error:?}"));
        }
    }
}

fn block_on_<F>(fut: F) -> F::Output
where
    F: core::future::Future,
{
    let mut fut = core::pin::pin!(fut);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    for _ in 0usize..16384usize {
        if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future 在 16384 次轮询内仍未就绪");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试样本与 wire 期望
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// Unit 样本：`{"id":1,"title":"hi","tags":["a","b"],"kind":["Unit",null]}`。
fn sample_unit_() -> Message {
    Message {
        id_: 1u64,
        title_: AbsString::from("hi"),
        tags_: vec![AbsString::from("a"), AbsString::from("b")],
        kind_: Kind::Unit,
    }
}

/// Num 样本：`{"id":7,"title":"t","tags":[],"kind":["Num",123]}`。
fn sample_num_() -> Message {
    Message {
        id_: 7u64,
        title_: AbsString::from("t"),
        tags_: Vec::new(),
        kind_: Kind::Num(123u64),
    }
}

/// 转义样本：title 含 `"`、`\`、换行；tags 含 `"`。
fn sample_escape_() -> Message {
    Message {
        id_: 2u64,
        title_: AbsString::from("a\"b\\c\nd"),
        tags_: vec![AbsString::from("x\"y")],
        kind_: Kind::Num(0u64),
    }
}

/// Unit 样本的期望 wire 字节。
fn wire_unit_() -> Vec<u8> {
    br#"{"id":1,"title":"hi","tags":["a","b"],"kind":["Unit",null]}"#.to_vec()
}

/// Num 样本的期望 wire 字节。
fn wire_num_() -> Vec<u8> {
    br#"{"id":7,"title":"t","tags":[],"kind":["Num",123]}"#.to_vec()
}

/// 转义样本的期望 wire 字节（`"`→`\"`、`\`→`\\`、换行→`\n`）。
fn wire_escape_() -> Vec<u8> {
    br#"{"id":2,"title":"a\"b\\c\nd","tags":["x\"y"],"kind":["Num",0]}"#.to_vec()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证紧凑 JSON 的逐字节 wire 结构。
/// Verify the compact-JSON wire structure byte-for-byte.
///
/// - 目标 / Goal：对象写 `{"name":value,...}`、未知长度数组写 `[...]`、enum
///   统一写 `["VariantName",payload]`（Unit payload 为 `null`）、字符串按 JSON
///   规则转义（`\"`/`\\`/`\n`）。
///   / Objects are `{"name":value,...}`, arrays are `[...]`, enums are
///   `["VariantName",payload]` (with `null` for Unit), and strings use JSON
///   escapes (`\"`/`\\`/`\n`).
/// - 手段 / Method：对 Unit / Num / 转义三个样本做 1 字节窗口同步编码。
///   / Encode the Unit / Num / escape samples through a 1-byte sync window.
/// - 判定 / Criteria：每段字节序列与手写 wire 逐字节相等。
///   / Each byte sequence equals the hand-written wire byte-for-byte.
#[test]
fn wire_exact_bytes_() {
    assert_eq!(
        encode_sync_bytes_(&sample_unit_(), &compact_config_()).expect("Unit 编码不应失败"),
        wire_unit_()
    );
    assert_eq!(
        encode_sync_bytes_(&sample_num_(), &compact_config_()).expect("Num 编码不应失败"),
        wire_num_()
    );
    assert_eq!(
        encode_sync_bytes_(&sample_escape_(), &compact_config_()).expect("转义编码不应失败"),
        wire_escape_()
    );
}

/// 验证 1 字节窗口的同步编码 → 同步解码往返。
/// Verify one-byte-window sync encode then sync decode round-trip.
///
/// - 目标 / Goal：产品机在 1 字节输出窗口下写出完整紧凑 JSON，在 1 字节输入
///   窗口（`BufReader` capacity = 1）下解回同一用户类型。
///   / The encoder writes full compact JSON through a 1-byte output window and the
///   decoder reads it back through a 1-byte input window.
/// - 手段 / Method：对 Unit / Num / 转义三个样本分别编码、解码。
///   / Encode and decode the Unit / Num / escape samples.
/// - 判定 / Criteria：编码字节等于手写 wire，解码输出等于样本。
///   / Bytes equal the hand-written wire and decoded output equals the sample.
#[test]
fn sync_one_byte_window_roundtrip_() {
    for (sample, expected_wire) in [
        (sample_unit_(), wire_unit_()),
        (sample_num_(), wire_num_()),
        (sample_escape_(), wire_escape_()),
    ] {
        let bytes = encode_sync_bytes_(&sample, &compact_config_()).expect("同步编码不应失败");
        assert_eq!(bytes, expected_wire);
        let decoded = decode_sync_bytes_(&bytes, &compact_config_()).expect("同步解码不应失败");
        assert_eq!(decoded, sample);
    }
}

/// 验证真实异步编解码与同步完全一致。
/// Verify real async encode/decode matches the sync path exactly.
///
/// - 目标 / Goal：同一产品机在 `abs_buff` 异步设备（1 字节 demand）下产出与
///   同步一致的字节和输出。
///   / The same product machines produce identical bytes and output on `abs_buff`
///   devices with a 1-byte demand.
/// - 手段 / Method：先取同步字节，再跑异步编码与异步解码。
///   / Take the sync bytes, then run async encode and async decode.
/// - 判定 / Criteria：异步编码字节 == 同步字节；异步解码输出 == 同步输出 ==
///   样本。
///   / Async encode equals sync bytes; async decode equals sync output and the
///   sample.
#[test]
fn async_matches_sync_() {
    for sample in [sample_unit_(), sample_num_(), sample_escape_()] {
        let sync_bytes = encode_sync_bytes_(&sample, &compact_config_()).expect("同步编码不应失败");
        let async_bytes =
            encode_async_bytes_(&sample, &compact_config_()).expect("异步编码不应失败");
        assert_eq!(async_bytes, sync_bytes);
        let sync_decoded =
            decode_sync_bytes_(&sync_bytes, &compact_config_()).expect("同步解码不应失败");
        let async_decoded =
            decode_async_bytes_(&sync_bytes, &compact_config_()).expect("异步解码不应失败");
        assert_eq!(async_decoded, sync_decoded);
        assert_eq!(async_decoded, sample);
    }
}

/// 验证未知字段名的错误类别与绝对偏移。
/// Verify the unknown-field-name error kind and absolute offset.
///
/// - 目标 / Goal：对象中出现 schema 未声明的字段名时 parser 报 `UnknownField`，
///   产品机给出「字段名 + 冒号」结束处的绝对偏移（`{` 1 + `"nope"` 6 + `:` 1 = 8）。
///   / An undeclared field name yields `UnknownField` with the absolute offset at
///   the end of name+colon (`{` 1 + `"nope"` 6 + `:` 1 = 8).
/// - 手段 / Method：构造 `{"nope":1}` 并用 1 字节窗口解码。
///   / Build `{"nope":1}` and decode through a 1-byte window.
/// - 判定 / Criteria：错误种类为 `Message(UnknownField)`，`sum() == 8`。
///   / The kind is `Message(UnknownField)` and `sum() == 8`.
#[test]
fn error_unknown_field_name_() {
    let bytes = br#"{"nope":1}"#;
    match decode_sync_bytes_(bytes, &compact_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Message(TrMessageError::UnknownField)
            );
            assert_eq!(error.sum(), 8usize);
        }
        other => panic!("期望 UnknownField，实际 {other:?}"),
    }
}

/// 验证未知 variant 名的错误类别与绝对偏移。
/// Verify the unknown-variant-name error kind and absolute offset.
///
/// - 目标 / Goal：union 数组的 variant 名不是 schema 声明时子机报
///   `UnknownVariant`，绝对偏移为 variant 名字符串结束处。
///   / An undeclared variant name in the union array yields `UnknownVariant` with
///   the offset at the end of the variant-name string.
/// - 手段 / Method：构造 `{"id":1,"title":"hi","tags":[],"kind":["Nope",null]}`
///   并做 1 字节窗口解码。
///   / Build the wire with `["Nope",null]` and decode through a 1-byte window.
/// - 判定 / Criteria：错误种类为 `Message(UnknownVariant)`，`sum() == 45`
///   （`{`+`"id":1,`=8、`"title":"hi",`=13、`"tags":[],`=10、`"kind":`=7、`[`=1、
///   `"Nope"`=6）。
///   / The kind is `Message(UnknownVariant)` and `sum() == 45`.
#[test]
fn error_unknown_variant_() {
    let bytes = br#"{"id":1,"title":"hi","tags":[],"kind":["Nope",null]}"#;
    match decode_sync_bytes_(bytes, &compact_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Message(TrMessageError::UnknownVariant)
            );
            assert_eq!(error.sum(), 45usize);
        }
        other => panic!("期望 UnknownVariant，实际 {other:?}"),
    }
}

/// 验证缺字段错误。
/// Verify the missing-field error.
///
/// - 目标 / Goal：对象只含 `id` 时，`}` 处的 `StructEnd` 触发 `MissingField`。
///   / When the object only contains `id`, `StructEnd` at `}` triggers
///   `MissingField`.
/// - 手段 / Method：构造 `{"id":1}` 并做 1 字节窗口解码。
///   / Build `{"id":1}` and decode through a 1-byte window.
/// - 判定 / Criteria：错误种类为 `Message(MissingField)`，`sum() == 8`
///   （整个对象长度）。
///   / The kind is `Message(MissingField)` and `sum() == 8`.
#[test]
fn error_missing_field_() {
    let bytes = br#"{"id":1}"#;
    match decode_sync_bytes_(bytes, &compact_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Message(TrMessageError::MissingField)
            );
            assert_eq!(error.sum(), 8usize);
        }
        other => panic!("期望 MissingField，实际 {other:?}"),
    }
}

/// 验证缺逗号的语法错误与绝对偏移。
/// Verify the missing-comma syntax error and absolute offset.
///
/// - 目标 / Goal：字段之间缺少 `,` 时，token 层在下一个 `"` 处报
///   `Token(InvalidSyntax)`，绝对偏移为该 `"` 之前已消费的 7 字节。
///   / A missing `,` between fields makes the token layer report
///   `Token(InvalidSyntax)` at the next `"`, offset 7 (bytes consumed before it).
/// - 手段 / Method：构造 `{"id":1"title":"hi"}` 并做 1 字节窗口解码。
///   / Build `{"id":1"title":"hi"}` and decode through a 1-byte window.
/// - 判定 / Criteria：错误种类为 `Token(InvalidSyntax)`，`sum() == 7`。
///   / The kind is `Token(InvalidSyntax)` and `sum() == 7`.
#[test]
fn error_missing_comma_() {
    let bytes = br#"{"id":1"title":"hi"}"#;
    match decode_sync_bytes_(bytes, &compact_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Token(JsonDecodeKind::InvalidSyntax)
            );
            assert_eq!(error.sum(), 7usize);
        }
        other => panic!("期望 InvalidSyntax，实际 {other:?}"),
    }
}

/// 验证缺冒号的语法错误与绝对偏移。
/// Verify the missing-colon syntax error and absolute offset.
///
/// - 目标 / Goal：字段名后缺少 `:` 时，token 层在值处报 `Token(InvalidSyntax)`，
///   绝对偏移为字段名结束处（`{` 1 + `"id"` 4 = 5）。
///   / A missing `:` after a field name makes the token layer report
///   `Token(InvalidSyntax)` at the value, offset 5.
/// - 手段 / Method：构造 `{"id" 1}` 并做 1 字节窗口解码。
///   / Build `{"id" 1}` and decode through a 1-byte window.
/// - 判定 / Criteria：错误种类为 `Token(InvalidSyntax)`，`sum() == 6`
///   （`{`+`"id"`=5，冒号前空白已被跳过）。
///   / The kind is `Token(InvalidSyntax)` and `sum() == 6`.
#[test]
fn error_missing_colon_() {
    let bytes = br#"{"id" 1}"#;
    match decode_sync_bytes_(bytes, &compact_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Token(JsonDecodeKind::InvalidSyntax)
            );
            assert_eq!(error.sum(), 6usize);
        }
        other => panic!("期望 InvalidSyntax，实际 {other:?}"),
    }
}

/// 验证对象尾逗号的语法错误与绝对偏移。
/// Verify the object trailing-comma syntax error and absolute offset.
///
/// - 目标 / Goal：`{"id":1,}` 的尾逗号在逗号后遇到 `}` 时报
///   `Token(InvalidSyntax)`，绝对偏移为逗号之后（8）。
///   / The trailing comma in `{"id":1,}` reports `Token(InvalidSyntax)` at the
///   `}` after the comma, offset 8.
/// - 手段 / Method：构造 `{"id":1,}` 并做 1 字节窗口解码。
///   / Build `{"id":1,}` and decode through a 1-byte window.
/// - 判定 / Criteria：错误种类为 `Token(InvalidSyntax)`，`sum() == 8`。
///   / The kind is `Token(InvalidSyntax)` and `sum() == 8`.
#[test]
fn error_object_trailing_comma_() {
    let bytes = br#"{"id":1,}"#;
    match decode_sync_bytes_(bytes, &compact_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Token(JsonDecodeKind::InvalidSyntax)
            );
            assert_eq!(error.sum(), 8usize);
        }
        other => panic!("期望 InvalidSyntax，实际 {other:?}"),
    }
}

/// 验证数组尾逗号的语法错误。
/// Verify the array trailing-comma syntax error.
///
/// - 目标 / Goal：`["a",]` 形如 `tags:["a",]` 的尾逗号在逗号后遇到 `]` 时报
///   `Token(InvalidSyntax)`，绝对偏移为逗号之后。
///   / A trailing comma like `tags:["a",]` reports `Token(InvalidSyntax)` at the
///   `]` after the comma.
/// - 手段 / Method：构造
///   `{"id":1,"title":"hi","tags":["a",],"kind":["Unit",null]}` 并做 1 字节窗口
///   解码。
///   / Build the wire with `tags:["a",]` and decode through a 1-byte window.
/// - 判定 / Criteria：错误种类为 `Token(InvalidSyntax)`，`sum() == 33`
///   （`{"id":1,"title":"hi","tags":["a",` 共 33 字节，`]` 之前）。
///   / The kind is `Token(InvalidSyntax)` and `sum() == 33`.
#[test]
fn error_array_trailing_comma_() {
    let bytes = br#"{"id":1,"title":"hi","tags":["a",],"kind":["Unit",null]}"#;
    match decode_sync_bytes_(bytes, &compact_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Token(JsonDecodeKind::InvalidSyntax)
            );
            assert_eq!(error.sum(), 33usize);
        }
        other => panic!("期望 InvalidSyntax，实际 {other:?}"),
    }
}

/// 验证截断输入的错误定位。
/// Verify the truncated-input error location.
///
/// - 目标 / Goal：输入在对象中间结束时，驱动按 token 层截断语义报
///   `Token(UnexpectedEof)`，偏移为已消费字节数（7）。
///   / When input ends inside the object, the driver reports
///   `Token(UnexpectedEof)` with offset 7 (consumed bytes).
/// - 手段 / Method：构造 `{"id":1`（无闭合 `}`）并做 1 字节窗口解码。
///   / Build `{"id":1` (no closing `}`) and decode through a 1-byte window.
/// - 判定 / Criteria：错误种类为 `Token(UnexpectedEof)`，`read() == 0`、
///   `sum() == 7`。
///   / The kind is `Token(UnexpectedEof)`, `read() == 0`, `sum() == 7`.
#[test]
fn error_truncated_() {
    let bytes = br#"{"id":1"#;
    match decode_sync_bytes_(bytes, &compact_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof)
            );
            assert_eq!(error.read(), 0usize);
            assert_eq!(error.sum(), 7usize);
        }
        other => panic!("期望 UnexpectedEof，实际 {other:?}"),
    }
}
