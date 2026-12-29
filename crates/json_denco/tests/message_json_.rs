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
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
    message::{
        DecodeAction, DuplicatePolicy, ElemKind, EncodeAck, EncodeAction, EncodeValue, FieldKey,
        FieldRef, MessageConfig, OptionRepr, OrderPolicy, TagWidth, TokenEvent, TokenKind,
        TrMessageDecoder, TrMessageEncoder, TrMessageError, UnknownPolicy, ValueRef,
    },
};
use abs_str::String as AbsString;
use json_denco::{
    JsonDecodeKind, JsonEncodeError, JsonEncodeKind,
    message::{
        JsonDecodeState, JsonDecoder, JsonEncodeState, JsonEncoder, JsonFormatConfig,
        JsonMessageDecodeError, JsonMessageDecodeKind, JsonMessageDecoder, JsonMessageEncoder,
    },
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// schema 常量
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Message` 的声明字段个数（含可缺省 `opt`）。
const MESSAGE_FIELD_COUNT: usize = 5usize;
/// `Message` 的必需字段个数（不含 `opt`）。
const MESSAGE_REQUIRED_COUNT: usize = 4usize;
/// `Message` 的 `opt` 字段下标。
const MESSAGE_FIELD_OPT: usize = 4usize;
/// `Message` 字段名（声明顺序；JSON 只用 name）。
const MESSAGE_FIELD_NAMES: [&str; MESSAGE_FIELD_COUNT] = ["id", "title", "tags", "kind", "opt"];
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
    /// `opt` 字段：`None` = 缺席，`Some(None)` = 显式 `null`，`Some(Some(v))` = 有值。
    opt_: Option<Option<u64>>,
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
    OptValue,
    Done,
}

/// `Message` 解码父机：字段 key 按 `Name` 匹配，`kind` 委托 enum 子机。
#[derive(Debug)]
struct MessageParser {
    state_: MessageDecodeState,
    /// 解码策略（来自 `JsonFormatConfig.message`）。
    policies_: MessageConfig,
    /// `OrderPolicy::Fixed` 下上一个已知字段下标。
    last_index_: Option<usize>,
    seen_: [bool; MESSAGE_FIELD_COUNT],
    id_: Option<u64>,
    title_: Option<AbsString<Global>>,
    tags_: Vec<AbsString<Global>>,
    kind_parser_: Option<KindParser>,
    kind_value_: Option<Kind>,
    /// `opt` 字段：`None` = 缺席，`Some(None)` = 显式 null，`Some(Some(v))` = 有值。
    opt_: Option<Option<u64>>,
    output_: Option<Message>,
}

impl MessageParser {
    fn new_(config: &JsonFormatConfig) -> Self {
        MessageParser {
            state_: MessageDecodeState::Start,
            policies_: config.message,
            last_index_: None,
            seen_: [false; MESSAGE_FIELD_COUNT],
            id_: None,
            title_: None,
            tags_: Vec::new(),
            kind_parser_: None,
            kind_value_: None,
            opt_: None,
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
    /// 清空某字段已收的值（`DuplicatePolicy::Last` 覆盖时使用）。
    fn clear_field_(&mut self, index: usize) {
        match index {
            0usize => self.id_ = None,
            1usize => self.title_ = None,
            2usize => self.tags_ = Vec::new(),
            3usize => self.kind_value_ = None,
            _ => self.opt_ = None,
        }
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
            3usize => {
                // A 风格组合：创建 enum 子机并交回它的首个动作。
                let child = KindParser::new_();
                let action = child.start();
                self.kind_parser_ = Some(child);
                self.state_ = MessageDecodeState::KindActive;
                action
            }
            _ => {
                self.state_ = MessageDecodeState::OptValue;
                DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                }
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
                // `opt` 可缺席，因此允许 present_count = 4 或 5（JSON 通常为 None）。
                if let Some(count) = count
                    && count != MESSAGE_FIELD_COUNT
                    && count != MESSAGE_REQUIRED_COUNT
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = MessageDecodeState::Fields;
                self.last_index_ = None;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (MessageDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Name(name))) => {
                let Some(index) = Self::field_index_(name) else {
                    // 未知字段：Skip 时交给 token 层跳过该值，状态留在 Fields。
                    return match self.policies_.unknown {
                        UnknownPolicy::Skip => Ok(DecodeAction::SkipValue),
                        UnknownPolicy::Error => Err(TrMessageError::UnknownField),
                    };
                };
                if self.seen_[index] {
                    return match self.policies_.duplicate {
                        DuplicatePolicy::Error => Err(TrMessageError::DuplicateField),
                        // 保留第一次：跳过重复出现的值，状态留在 Fields。
                        DuplicatePolicy::First => Ok(DecodeAction::SkipValue),
                        // 保留最后一次：清空旧值后重新接收。
                        DuplicatePolicy::Last => {
                            self.clear_field_(index);
                            Ok(self.enter_field_(index))
                        }
                    };
                }
                if self.policies_.order == OrderPolicy::Fixed
                    && let Some(last_index) = self.last_index_
                    && index <= last_index
                {
                    return Err(TrMessageError::OrderViolation);
                }
                self.last_index_ = Some(index);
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
                    elem: ElemKind::Value(TokenKind::String),
                    allow_null: false,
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
                    elem: ElemKind::Value(TokenKind::String),
                    allow_null: false,
                })
            }
            (MessageDecodeState::TagsElem, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (MessageDecodeState::TagsElem, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            (
                MessageDecodeState::OptValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.opt_ = Some(Some(value));
                Ok(self.after_value_())
            }
            (
                MessageDecodeState::OptValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::Null,
                },
            ) => {
                self.opt_ = Some(None);
                Ok(self.after_value_())
            }
            (MessageDecodeState::OptValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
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
                if !self.seen_[..MESSAGE_REQUIRED_COUNT]
                    .iter()
                    .all(|seen| *seen)
                {
                    return Err(TrMessageError::MissingField);
                }
                let id = self.id_.take().ok_or(TrMessageError::MissingField)?;
                let title = self.title_.take().ok_or(TrMessageError::MissingField)?;
                let tags = core::mem::take(&mut self.tags_);
                let kind = self
                    .kind_value_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                let opt = self.opt_.take();
                self.output_ = Some(Message {
                    id_: id,
                    title_: title,
                    tags_: tags,
                    kind_: kind,
                    opt_: opt,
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
    type Value = Kind;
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
                value: EncodeValue::Null,
            },
            KindEncodeState::NumValue => match self.value_ {
                Kind::Num(value) => EncodeAction::WriteValue {
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(*value),
                },
                Kind::Unit => EncodeAction::WriteValue {
                    kind: TokenKind::Unit,
                    value: EncodeValue::Null,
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
    type Value = Message;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v Message = self.value_;
        match self.state_ {
            MessageEncodeState::Start => EncodeAction::WriteStructBegin {
                // `opt` 缺席时少写一个字段（OptionRepr::Absent 的编码侧表现）。
                count: MESSAGE_REQUIRED_COUNT + usize::from(value.opt_.is_some()),
                key_width: Self::TAG_WIDTH,
            },
            MessageEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: message_field_ref_(0usize),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(value.id_),
                },
                1usize => EncodeAction::WriteField {
                    field: message_field_ref_(1usize),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::String,
                    value: EncodeValue::String(&value.title_),
                },
                2usize => EncodeAction::WriteFieldBegin {
                    field: message_field_ref_(2usize),
                    key_width: Self::TAG_WIDTH,
                },
                3usize => EncodeAction::WriteFieldBegin {
                    field: message_field_ref_(3usize),
                    key_width: Self::TAG_WIDTH,
                },
                4usize if value.opt_.is_some() => EncodeAction::WriteField {
                    field: message_field_ref_(4usize),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: match value.opt_ {
                        Some(Some(inner)) => EncodeValue::U64(inner),
                        Some(None) | None => EncodeValue::Null,
                    },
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
                        value: EncodeValue::String(&value.tags_[self.tags_index_]),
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
                self.cursor_ = MESSAGE_FIELD_OPT;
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

/// 1 字节输出窗口同步编码（通用 generator）。
fn encode_sync_generic_<'v, G: TrMessageEncoder<'v>>(
    generator: &mut G,
    config: &JsonFormatConfig,
) -> Result<Vec<u8>, JsonEncodeError> {
    let mut state = JsonEncodeState::new();
    let mut machine = JsonMessageEncoder::new(generator, &mut state, config);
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

/// 1 字节输出窗口同步编码（`Message`）。
fn encode_sync_bytes_(
    message: &Message,
    config: &JsonFormatConfig,
) -> Result<Vec<u8>, JsonEncodeError> {
    let mut generator = MessageGen::new_(message);
    encode_sync_generic_(&mut generator, config)
}

/// 1 字节输入窗口同步解码（通用 parser）。
///
/// EOF 视为 token 层截断：按驱动语义合成
/// `JsonMessageDecodeKind::Token(UnexpectedEof)`，偏移为已消费字节数。
fn decode_sync_generic_<P: TrMessageDecoder>(
    mut parser: P,
    bytes: &[u8],
    config: &JsonFormatConfig,
) -> Result<P::Output, DecodeFailure> {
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

/// 1 字节输入窗口同步解码（`Message`）。
fn decode_sync_bytes_(bytes: &[u8], config: &JsonFormatConfig) -> Result<Message, DecodeFailure> {
    decode_sync_generic_(MessageParser::new_(config), bytes, config)
}

/// 通用异步编码核心（1 字节 demand）。
async fn encode_async_generic_<'v, G, W, C>(
    generator: &mut G,
    config: &JsonFormatConfig,
    writer: &mut W,
    cancel: C,
) -> Result<usize, String>
where
    G: TrMessageEncoder<'v>,
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
    <W as TrBuffTryWrite<u8>>::Err: fmt::Display,
{
    let mut state = JsonEncodeState::new();
    let mut machine = JsonMessageEncoder::new(generator, &mut state, config);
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

/// 通用异步编码（输出到 512 字节缓冲）。
fn encode_async_generic_bytes_<'v, G: TrMessageEncoder<'v>>(
    generator: &mut G,
    config: &JsonFormatConfig,
) -> Result<Vec<u8>, String> {
    let mut buf = [0u8; 512usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(encode_async_generic_(
        generator,
        config,
        &mut writer,
        NonCancellableToken::new(),
    ))?;
    Ok(buf[..sum].to_vec())
}

/// 真实异步编码（`Message`，1 字节 demand）。
fn encode_async_bytes_(message: &Message, config: &JsonFormatConfig) -> Result<Vec<u8>, String> {
    let mut generator = MessageGen::new_(message);
    encode_async_generic_bytes_(&mut generator, config)
}

/// 异步解码错误（结构化，便于断言类别与偏移）。
#[derive(Debug)]
enum AsyncDecodeFailure {
    Machine(JsonMessageDecodeError),
    /// 设备/契约错误：测试只把它转成 Debug 输出，字段本身不再单独读取。
    Other(#[allow(dead_code)] String),
}

/// 通用异步解码核心（1 字节 demand）。
async fn decode_async_generic_<P: TrMessageDecoder, R, C>(
    parser: &mut P,
    config: &JsonFormatConfig,
    reader: &mut R,
    cancel: C,
) -> Result<(), AsyncDecodeFailure>
where
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
    <R as TrBuffTryRead<u8>>::Err: fmt::Display,
{
    let mut state = JsonDecodeState::new();
    let mut machine = JsonMessageDecoder::new(parser, &mut state, config);
    let mut st = machine.status().map_err(AsyncDecodeFailure::Machine)?;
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
                            break 'drive Err(AsyncDecodeFailure::Other(String::from(
                                "异步解码窗口契约失败",
                            )));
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
                            break 'drive Err(AsyncDecodeFailure::Other(String::from(
                                "异步解码窗口契约失败",
                            )));
                        }
                        let _ = manual.commit(read);
                        break 'drive Err(AsyncDecodeFailure::Machine(error));
                    }
                }
            }
            if fed > 0usize
                && consumed == 0usize
                && matches!(st, DecodeMachineStatus::Progress { .. })
            {
                break 'drive Err(AsyncDecodeFailure::Other(String::from(
                    "异步解码窗口契约失败",
                )));
            }
        }
        if let Some(error) = x.pick_right()
            && error.err_tag().should_terminate()
            && matches!(st, DecodeMachineStatus::Progress { .. })
        {
            break 'drive Err(AsyncDecodeFailure::Other(format!(
                "异步解码设备错误：{error:?}"
            )));
        }
    }
}

/// 通用异步解码（返回 parser 的 `Output`）。
fn decode_async_generic_output_<P: TrMessageDecoder>(
    mut parser: P,
    bytes: &[u8],
    config: &JsonFormatConfig,
) -> Result<P::Output, AsyncDecodeFailure> {
    let mut reader = SliceBuffRead::new(bytes);
    block_on_(decode_async_generic_(
        &mut parser,
        config,
        &mut reader,
        NonCancellableToken::new(),
    ))?;
    parser
        .finish()
        .map_err(|_| AsyncDecodeFailure::Other(String::from("协议未完成")))
}

/// 结构化的异步解码错误（错误路径测试用；成功时返回 `Other` 说明意外成功）。
fn decode_async_error_<P: TrMessageDecoder>(
    mut parser: P,
    bytes: &[u8],
    config: &JsonFormatConfig,
) -> AsyncDecodeFailure {
    let mut reader = SliceBuffRead::new(bytes);
    match block_on_(decode_async_generic_(
        &mut parser,
        config,
        &mut reader,
        NonCancellableToken::new(),
    )) {
        Ok(()) => AsyncDecodeFailure::Other(String::from("异步解码意外成功")),
        Err(error) => error,
    }
}

/// 真实异步解码（`Message`，1 字节 demand）。
fn decode_async_bytes_(bytes: &[u8], config: &JsonFormatConfig) -> Result<Message, String> {
    let mut parser = MessageParser::new_(config);
    let mut reader = SliceBuffRead::new(bytes);
    block_on_(decode_async_generic_(
        &mut parser,
        config,
        &mut reader,
        NonCancellableToken::new(),
    ))
    .map_err(|error| format!("{error:?}"))?;
    parser.finish().map_err(|_| String::from("协议未完成"))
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
        opt_: None,
    }
}

/// Num 样本：`{"id":7,"title":"t","tags":[],"kind":["Num",123]}`。
fn sample_num_() -> Message {
    Message {
        id_: 7u64,
        title_: AbsString::from("t"),
        tags_: Vec::new(),
        kind_: Kind::Num(123u64),
        opt_: None,
    }
}

/// 转义样本：title 含 `"`、`\`、换行；tags 含 `"`。
fn sample_escape_() -> Message {
    Message {
        id_: 2u64,
        title_: AbsString::from("a\"b\\c\nd"),
        tags_: vec![AbsString::from("x\"y")],
        kind_: Kind::Num(0u64),
        opt_: None,
    }
}

/// `opt = Some(None)` 样本：`{"id":3,"title":"","tags":[],"kind":["Num",0],"opt":null}`。
fn sample_opt_null_() -> Message {
    Message {
        id_: 3u64,
        title_: AbsString::from(""),
        tags_: Vec::new(),
        kind_: Kind::Num(0u64),
        opt_: Some(None),
    }
}

/// `opt = Some(Some(9))` 样本：`{"id":3,"title":"","tags":[],"kind":["Num",0],"opt":9}`。
fn sample_opt_some_() -> Message {
    Message {
        id_: 3u64,
        title_: AbsString::from(""),
        tags_: Vec::new(),
        kind_: Kind::Num(0u64),
        opt_: Some(Some(9u64)),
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

/// 按四种策略组装 JSON 格式配置。
fn policy_config_(
    order: OrderPolicy,
    unknown: UnknownPolicy,
    duplicate: DuplicatePolicy,
    option_repr: OptionRepr,
) -> JsonFormatConfig {
    JsonFormatConfig::new(MessageConfig {
        order,
        unknown,
        duplicate,
        option_repr,
    })
}

/// 未知字段（值为嵌套对象/数组/转义字符串）的 wire。
fn wire_unknown_skip_() -> Vec<u8> {
    br#"{"id":1,"extra":{"a":[1,2,{"b":null}],"c":"x\"y"},"title":"hi","tags":["a","b"],"kind":["Unit",null]}"#
        .to_vec()
}

/// 重复 `id` key（先 1 后 99）的 wire。
fn wire_duplicate_id_() -> Vec<u8> {
    br#"{"id":1,"title":"hi","tags":["a","b"],"kind":["Unit",null],"id":99}"#.to_vec()
}

/// 字段顺序颠倒（title 在 id 之前）的 wire。
fn wire_title_before_id_() -> Vec<u8> {
    br#"{"title":"hi","id":1,"tags":["a","b"],"kind":["Unit",null]}"#.to_vec()
}

/// `opt = Some(None)` 的 wire。
fn wire_opt_null_() -> Vec<u8> {
    br#"{"id":3,"title":"","tags":[],"kind":["Num",0],"opt":null}"#.to_vec()
}

/// `opt = Some(Some(9))` 的 wire。
fn wire_opt_some_() -> Vec<u8> {
    br#"{"id":3,"title":"","tags":[],"kind":["Num",0],"opt":9}"#.to_vec()
}

/// 未知字段值为非法 JSON（`{"a":[}`）的 wire（宽松跳过行为测试用）。
fn wire_skip_nested_error_() -> Vec<u8> {
    br#"{"id":1,"extra":{"a":[},"title":"hi","tags":["a","b"],"kind":["Unit",null]}"#.to_vec()
}

/// `id` 换成给定值的 Unit 样本。
fn sample_unit_with_id_(id: u64) -> Message {
    let mut sample = sample_unit_();
    sample.id_ = id;
    sample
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

/// 验证 `UnknownPolicy::Skip` 跳过嵌套对象/数组/转义字符串未知字段。
/// Verify `UnknownPolicy::Skip` for an unknown field whose value is a nested
/// object/array/escaped string.
///
/// - 目标 / Goal：JSON 未知字段 `"extra"` 的值是嵌套对象/数组/转义字符串时，
///   token 层 `SkipValue` 跨 1 字节窗口跳过恰好一个完整 JSON 值，输出不含未知
///   字段；sync 1 字节与真实异步一致。
///   / When the unknown `"extra"` value is a nested object/array/escaped string,
///   `SkipValue` skips exactly one complete JSON value across 1-byte windows; the
///   output excludes it and sync/async agree.
/// - 手段 / Method：wire 为
///   `{"id":1,"extra":{"a":[1,2,{"b":null}],"c":"x\"y"},"title":"hi",...}`，
///   用 `unknown=Skip` 配置做 1 字节同步解码与真实异步解码。
///   / Decode the wire with `unknown=Skip` through a 1-byte sync window and real
///   async.
/// - 判定 / Criteria：同步/异步结果都等于 4 字段样本（未知字段不落槽）。
///   / Both equal the 4-field sample (no slot for the unknown field).
#[test]
fn unknown_field_skip_() {
    let config = policy_config_(
        OrderPolicy::Any,
        UnknownPolicy::Skip,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    let wire = wire_unknown_skip_();
    let expected = sample_unit_();
    let decoded = decode_sync_bytes_(&wire, &config).expect("Skip 同步解码不应失败");
    assert_eq!(decoded, expected);
    let async_decoded = decode_async_bytes_(&wire, &config).expect("Skip 异步解码不应失败");
    assert_eq!(async_decoded, decoded);
}

/// 验证 `DuplicatePolicy::First`：重复 key 保留第一次的值。
/// Verify `DuplicatePolicy::First` keeps the first occurrence's value.
///
/// - 目标 / Goal：同一 JSON key 出现两次时保留首值，第二次的值被 `SkipValue`
///   跳过。
///   / A duplicated key keeps its first value; the second value is skipped.
/// - 手段 / Method：wire 为 `{"id":1,...,"id":99}`，用 `duplicate=First` 做 1
///   字节同步解码。
///   / Decode `{"id":1,...,"id":99}` with `duplicate=First` through a 1-byte window.
/// - 判定 / Criteria：输出 `id == 1`，其余字段等于原样本。
///   / Output `id == 1` and the other fields equal the original sample.
#[test]
fn duplicate_first_() {
    let config = policy_config_(
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::First,
        OptionRepr::Absent,
    );
    let decoded = decode_sync_bytes_(&wire_duplicate_id_(), &config)
        .expect("Duplicate First 同步解码不应失败");
    assert_eq!(decoded, sample_unit_());
    assert_eq!(decoded.id_, 1u64);
}

/// 验证 `DuplicatePolicy::Last`：重复 key 保留最后一次的值。
/// Verify `DuplicatePolicy::Last` keeps the last occurrence's value.
///
/// - 目标 / Goal：同一 JSON key 出现两次时清空旧值并覆盖为新值。
///   / A duplicated key clears the old value and overwrites it.
/// - 手段 / Method：wire 为 `{"id":1,...,"id":99}`，用 `duplicate=Last` 做 1
///   字节同步解码。
///   / Decode `{"id":1,...,"id":99}` with `duplicate=Last` through a 1-byte window.
/// - 判定 / Criteria：输出 `id == 99`，其余字段等于原样本。
///   / Output `id == 99` and the other fields equal the original sample.
#[test]
fn duplicate_last_() {
    let config = policy_config_(
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::Last,
        OptionRepr::Absent,
    );
    let decoded = decode_sync_bytes_(&wire_duplicate_id_(), &config)
        .expect("Duplicate Last 同步解码不应失败");
    assert_eq!(decoded, sample_unit_with_id_(99u64));
    assert_eq!(decoded.id_, 99u64);
}

/// 验证 `OrderPolicy::Fixed` 的字段顺序违规与绝对偏移。
/// Verify the `OrderPolicy::Fixed` field-order violation and absolute offset.
///
/// - 目标 / Goal：`title` 出现在 `id` 之前时 parser 报 `OrderViolation`，绝对
///   偏移为 `id` 字段（名+冒号）结束处；同一 wire 在 `order=Any` 下成功。
///   / When `title` precedes `id`, the parser reports `OrderViolation` with the
///   offset at the end of `"id":`; the same wire decodes with `order=Any`.
/// - 手段 / Method：wire 为 `{"title":"hi","id":1,...}`，分别用 `order=Fixed` 与
///   `order=Any` 做 1 字节同步解码。
///   / Decode the wire with `order=Fixed` and `order=Any` through 1-byte windows.
/// - 判定 / Criteria：Fixed 下为 `Message(OrderViolation)` 且 `sum() == 19`
///   （`{"title":"hi",`=14 + `"id"`=4 + `:`=1）；Any 下解码等于 4 字段样本。
///   / Fixed yields `Message(OrderViolation)` with `sum() == 19`; Any decodes to
///   the 4-field sample.
#[test]
fn order_fixed_violation_() {
    let wire = wire_title_before_id_();
    let fixed_config = policy_config_(
        OrderPolicy::Fixed,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    match decode_sync_bytes_(&wire, &fixed_config) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Message(TrMessageError::OrderViolation)
            );
            assert_eq!(error.sum(), 19usize);
        }
        other => panic!("期望 OrderViolation，实际 {other:?}"),
    }
    let any_config = policy_config_(
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    let decoded = decode_sync_bytes_(&wire, &any_config).expect("order=Any 解码不应失败");
    assert_eq!(decoded, sample_unit_());
}

/// 验证 `OptionRepr::Null` 与 `OptionRepr::Absent` 的 `null`/有值/缺席语义。
/// Verify `OptionRepr::Null` / `Absent` null, value and absent semantics.
///
/// - 目标 / Goal：`"opt":null` 解回 `Some(None)`；`"opt":9` 解回
///   `Some(Some(9))`；字段缺席（Absent 配置）解回 `None`；sync/async 往返一致。
///   / `"opt":null` decodes to `Some(None)`, `"opt":9` to `Some(Some(9))`, an
///   absent field (Absent config) to `None`, and sync/async agree.
/// - 手段 / Method：分别用 `option_repr=Null` / `Absent` 配置编解码三个样本。
///   / Encode/decode three samples with `option_repr=Null` / `Absent`.
/// - 判定 / Criteria：wire 逐字节等于手写 JSON；解码结果等于样本；异步与同步
///   一致。
///   / Wire equals hand-written JSON; decoded output equals samples; async equals
///   sync.
#[test]
fn option_repr_null_() {
    let null_config = policy_config_(
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
        OptionRepr::Null,
    );

    let sample_null = sample_opt_null_();
    assert_eq!(
        encode_sync_bytes_(&sample_null, &null_config).expect("null 编码不应失败"),
        wire_opt_null_()
    );
    assert_eq!(
        decode_sync_bytes_(&wire_opt_null_(), &null_config).expect("null 同步解码不应失败"),
        sample_null
    );
    assert_eq!(
        decode_async_bytes_(&wire_opt_null_(), &null_config).expect("null 异步解码不应失败"),
        sample_null
    );

    let sample_some = sample_opt_some_();
    assert_eq!(
        encode_sync_bytes_(&sample_some, &null_config).expect("Some 编码不应失败"),
        wire_opt_some_()
    );
    assert_eq!(
        decode_sync_bytes_(&wire_opt_some_(), &null_config).expect("Some 同步解码不应失败"),
        sample_some
    );

    let absent_config = policy_config_(
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    let absent_wire = wire_unit_();
    let absent_sample = sample_unit_();
    assert_eq!(
        decode_sync_bytes_(&absent_wire, &absent_config).expect("Absent 同步解码不应失败"),
        absent_sample
    );
    assert_eq!(
        encode_sync_bytes_(&absent_sample, &absent_config).expect("Absent 编码不应失败"),
        absent_wire
    );
}

/// 验证宽松跳过遇到非法嵌套 JSON 时的实际行为。
/// Verify the actual behavior of permissive skipping on malformed nested JSON.
///
/// - 目标 / Goal：Phase B 的 `SkipValue` 是宽松扫描（只跟踪括号深度 /
///   in_string / escape，不校验键/逗号/冒号）。因此 `"extra":{"a":[}` 这类非法
///   嵌套值不会被跳过逻辑自身报错，而可能把后续输入一并吞掉，最终由外层结构/
///   驱动报错。本测试如实固定该行为。
///   / Phase B skipping is permissive (only bracket depth / in_string / escape),
///   so a malformed value like `{"a":[}` is not rejected by the skip scanner
///   itself; it may swallow following input and the outer structure/driver
///   reports the error. This test pins the actual behavior.
/// - 手段 / Method：wire 为 `{"id":1,"extra":{"a":[},"title":"hi",...}`，用
///   `unknown=Skip` 做 1 字节同步解码。
///   / Decode with `unknown=Skip` through a 1-byte sync window.
/// - 判定 / Criteria：结果为 `Token(UnexpectedEof)`，`sum()` 等于整个 wire 长度
///   （宽松扫描吞掉剩余输入后驱动在 EOF 处合成截断错误）。
///   / The result is `Token(UnexpectedEof)` with `sum()` equal to the whole wire
///   length (the permissive scan swallows the rest and the driver synthesizes EOF).
#[test]
fn skip_nested_error_() {
    let config = policy_config_(
        OrderPolicy::Any,
        UnknownPolicy::Skip,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    let wire = wire_skip_nested_error_();
    match decode_sync_bytes_(&wire, &config) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof)
            );
            assert_eq!(error.sum(), wire.len());
        }
        other => panic!("期望宽松扫描后由驱动报 EOF，实际 {other:?}"),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 边界用例：bytes / 空白输入 / 嵌套消息 / 不支持转义 / 异步错误 / Skip 边界
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 简单字段身份（JSON 只用 name）。
fn simple_field_ref_(index: usize, name: &'static str) -> FieldRef {
    FieldRef {
        index,
        name,
        tag: 0u32,
    }
}

// -- bytes 端到端 ------------------------------------------------------------

/// bytes 端到端样本：`{"id":1,"data":[1,2,3]}`。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ByteMessage {
    id_: u64,
    data_: Vec<u8>,
}

/// `ByteMessage` 的解码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ByteDecodeState {
    Start,
    Fields,
    IdValue,
    DataValue,
    Done,
}

/// `ByteMessage` 的 parser（`data` 走 `TokenKind::Bytes` 数字数组）。
#[derive(Debug)]
struct ByteParser {
    state_: ByteDecodeState,
    id_: Option<u64>,
    data_: Option<Vec<u8>>,
    output_: Option<ByteMessage>,
}

impl ByteParser {
    fn new_() -> Self {
        ByteParser {
            state_: ByteDecodeState::Start,
            id_: None,
            data_: None,
            output_: None,
        }
    }
}

impl TrMessageDecoder for ByteParser {
    type Output = ByteMessage;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (ByteDecodeState::Start, TokenEvent::StructBegin { .. }) => {
                self.state_ = ByteDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (ByteDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Name(name))) => match name {
                "id" => {
                    self.state_ = ByteDecodeState::IdValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
                "data" => {
                    self.state_ = ByteDecodeState::DataValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::Bytes,
                    })
                }
                _ => Err(TrMessageError::UnknownField),
            },
            (
                ByteDecodeState::IdValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                self.state_ = ByteDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                ByteDecodeState::DataValue,
                TokenEvent::Value {
                    kind: TokenKind::Bytes,
                    value: ValueRef::Bytes(value),
                },
            ) => {
                self.data_ = Some(value.to_vec());
                self.state_ = ByteDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (ByteDecodeState::Fields, TokenEvent::StructEnd) => {
                let id = self.id_.take().ok_or(TrMessageError::MissingField)?;
                let data = self.data_.take().ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(ByteMessage {
                    id_: id,
                    data_: data,
                });
                self.state_ = ByteDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<ByteMessage, Self> {
        match self.output_ {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// bytes 端到端样本的编码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ByteEncodeState {
    Start,
    Fields,
    Done,
}

/// bytes 端到端样本的 generator。
struct ByteGen<'v> {
    value_: &'v ByteMessage,
    state_: ByteEncodeState,
    cursor_: usize,
}

impl<'v> ByteGen<'v> {
    fn new_(value: &'v ByteMessage) -> Self {
        ByteGen {
            value_: value,
            state_: ByteEncodeState::Start,
            cursor_: 0usize,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for ByteGen<'v> {
    type Value = [u8];
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v ByteMessage = self.value_;
        match self.state_ {
            ByteEncodeState::Start => EncodeAction::WriteStructBegin {
                count: 2usize,
                key_width: Self::TAG_WIDTH,
            },
            ByteEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: simple_field_ref_(0usize, "id"),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(value.id_),
                },
                1usize => EncodeAction::WriteField {
                    field: simple_field_ref_(1usize, "data"),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::Bytes,
                    value: EncodeValue::Bytes(&value.data_),
                },
                _ => EncodeAction::WriteStructEnd,
            },
            ByteEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (ByteEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = ByteEncodeState::Fields;
            }
            (ByteEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (ByteEncodeState::Fields, EncodeAck::StructEnd) => {
                self.state_ = ByteEncodeState::Done;
            }
            _ => {}
        }
    }
}

/// bytes 端到端样本的期望 wire。
fn wire_byte_(id: u64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(format!("{{\"id\":{id},\"data\":[").as_bytes());
    for (index, byte) in data.iter().enumerate() {
        if index > 0usize {
            out.push(b',');
        }
        out.extend_from_slice(byte.to_string().as_bytes());
    }
    out.extend_from_slice(b"]}");
    out
}

/// 验证 bytes 字段（JSON 数字数组）的 1 字节 sync/async 端到端。
/// Verify the bytes field (JSON number array) end-to-end through 1-byte sync/async.
///
/// - 目标 / Goal：`Vec<u8>` 编码为 JSON 数字数组（`[1,2,3]` / `[]`），1 字节
///   窗口下 sync/async 往返一致。
///   / `Vec<u8>` encodes as a JSON number array (`[1,2,3]` / `[]`) and round-trips
///   through 1-byte sync/async windows.
/// - 手段 / Method：`ByteGen`/`ByteParser` 对非空与空 data 各做 sync 编码 +
///   sync/async 解码。
///   / `ByteGen`/`ByteParser` run sync encode plus sync/async decode for non-empty
///   and empty data.
/// - 判定 / Criteria：wire 逐字节等于手写 JSON；解码输出等于样本。
///   / Wire equals hand-written JSON and decoded output equals the sample.
#[test]
fn bytes_end_to_end_() {
    let config = compact_config_();
    for sample in [
        ByteMessage {
            id_: 1u64,
            data_: vec![1u8, 2, 3],
        },
        ByteMessage {
            id_: 1u64,
            data_: Vec::new(),
        },
    ] {
        let expected = wire_byte_(sample.id_, &sample.data_);
        let mut generator = ByteGen::new_(&sample);
        let wire = encode_sync_generic_(&mut generator, &config).expect("bytes 编码不应失败");
        assert_eq!(wire, expected);
        let decoded = decode_sync_generic_(ByteParser::new_(), &wire, &config)
            .expect("bytes sync 解码不应失败");
        assert_eq!(decoded, sample);
        let async_decoded = decode_async_generic_output_(ByteParser::new_(), &wire, &config)
            .expect("bytes async 解码不应失败");
        assert_eq!(async_decoded, sample);
    }
}

// -- 带空白输入 --------------------------------------------------------------

/// 验证带空白（空格/换行/制表/`\r\n`）的 JSON 输入跨 1 字节窗口解码。
/// Verify decoding whitespace-rich JSON across 1-byte windows.
///
/// - 目标 / Goal：token 层在任意结构位置跳过 JSON 空白，因此 pretty 版输入解出
///   与紧凑版相同的用户类型。
///   / The token layer skips JSON whitespace at any structural position, so a
///   pretty-printed input decodes to the same user type as the compact one.
/// - 手段 / Method：构造含 ` `、`\n`、`\t`、`\r\n` 的 Unit 样本 JSON，用 1 字节
///   `BufReader` 同步解码（并对比紧痶编码的同步解码结果）。
///   / Build a whitespace-rich Unit JSON and decode it through a 1-byte
///   `BufReader` (and compare with the compact encoding).
/// - 判定 / Criteria：解码输出等于紧凑样本。
///   / The decoded output equals the compact sample.
#[test]
fn whitespace_input_() {
    let pretty = b"{ \"id\" : 1 ,\n\t\"title\" : \"hi\" ,\r\n \"tags\" : [ \"a\" , \"b\" ] , \"kind\" : [ \"Unit\" , null ] }";
    let decoded = decode_sync_bytes_(pretty, &compact_config_()).expect("带空白输入解码不应失败");
    assert_eq!(decoded, sample_unit_());
    assert_eq!(
        encode_sync_bytes_(&decoded, &compact_config_()).expect("紧凑重编码不应失败"),
        wire_unit_()
    );
}

// -- 嵌套有效消息 ------------------------------------------------------------

/// 内层样本：`{"code":2,"label":"x"}`。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Inner {
    code_: u64,
    label_: AbsString<Global>,
}

/// 外层样本：`{"id":1,"inner":{"code":2,"label":"x"}}`。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Outer {
    id_: u64,
    inner_: Inner,
}

/// `Inner` 的解码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerDecodeState {
    Start,
    Fields,
    CodeValue,
    LabelValue,
    Done,
}

/// `Inner` 的 parser。
#[derive(Debug)]
struct InnerParser {
    state_: InnerDecodeState,
    code_: Option<u64>,
    label_: Option<AbsString<Global>>,
    output_: Option<Inner>,
}

impl InnerParser {
    fn new_() -> Self {
        InnerParser {
            state_: InnerDecodeState::Start,
            code_: None,
            label_: None,
            output_: None,
        }
    }
}

impl TrMessageDecoder for InnerParser {
    type Output = Inner;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (InnerDecodeState::Start, TokenEvent::StructBegin { .. }) => {
                self.state_ = InnerDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (InnerDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Name(name))) => match name {
                "code" => {
                    self.state_ = InnerDecodeState::CodeValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
                "label" => {
                    self.state_ = InnerDecodeState::LabelValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::String,
                    })
                }
                _ => Err(TrMessageError::UnknownField),
            },
            (
                InnerDecodeState::CodeValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.code_ = Some(value);
                self.state_ = InnerDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                InnerDecodeState::LabelValue,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
            ) => {
                self.label_ = Some(AbsString::from_str_in(text, Global));
                self.state_ = InnerDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (InnerDecodeState::Fields, TokenEvent::StructEnd) => {
                let code = self.code_.take().ok_or(TrMessageError::MissingField)?;
                let label = self.label_.take().ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Inner {
                    code_: code,
                    label_: label,
                });
                self.state_ = InnerDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Inner, Self> {
        match self.output_ {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `Outer` 的解码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OuterDecodeState {
    Start,
    Fields,
    IdValue,
    InnerActive,
    Done,
}

/// `Outer` 的 parser（`inner` 以 A 风格子机组合）。
#[derive(Debug)]
struct OuterParser {
    state_: OuterDecodeState,
    id_: Option<u64>,
    inner_parser_: Option<InnerParser>,
    inner_value_: Option<Inner>,
    output_: Option<Outer>,
}

impl OuterParser {
    fn new_() -> Self {
        OuterParser {
            state_: OuterDecodeState::Start,
            id_: None,
            inner_parser_: None,
            inner_value_: None,
            output_: None,
        }
    }
}

impl TrMessageDecoder for OuterParser {
    type Output = Outer;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (OuterDecodeState::Start, TokenEvent::StructBegin { .. }) => {
                self.state_ = OuterDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (OuterDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Name(name))) => match name {
                "id" => {
                    self.state_ = OuterDecodeState::IdValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
                "inner" => {
                    let child = InnerParser::new_();
                    let action = child.start();
                    self.inner_parser_ = Some(child);
                    self.state_ = OuterDecodeState::InnerActive;
                    Ok(action)
                }
                _ => Err(TrMessageError::UnknownField),
            },
            (
                OuterDecodeState::IdValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                self.state_ = OuterDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (OuterDecodeState::InnerActive, event) => {
                let child = self
                    .inner_parser_
                    .as_mut()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let action = child.on_event(event)?;
                if action != DecodeAction::Done {
                    return Ok(action);
                }
                let child = self
                    .inner_parser_
                    .take()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let inner = child.finish().map_err(|_| TrMessageError::MissingField)?;
                self.inner_value_ = Some(inner);
                self.state_ = OuterDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (OuterDecodeState::Fields, TokenEvent::StructEnd) => {
                let id = self.id_.take().ok_or(TrMessageError::MissingField)?;
                let inner = self
                    .inner_value_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Outer {
                    id_: id,
                    inner_: inner,
                });
                self.state_ = OuterDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Outer, Self> {
        match self.output_ {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `Inner` 的编码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerEncodeState {
    Start,
    Fields,
    Done,
}

/// `Inner` 的 generator。
struct InnerGen<'v> {
    value_: &'v Inner,
    state_: InnerEncodeState,
    cursor_: usize,
}

impl<'v> InnerGen<'v> {
    fn new_(value: &'v Inner) -> Self {
        InnerGen {
            value_: value,
            state_: InnerEncodeState::Start,
            cursor_: 0usize,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for InnerGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v Inner = self.value_;
        match self.state_ {
            InnerEncodeState::Start => EncodeAction::WriteStructBegin {
                count: 2usize,
                key_width: Self::TAG_WIDTH,
            },
            InnerEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: simple_field_ref_(0usize, "code"),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(value.code_),
                },
                1usize => EncodeAction::WriteField {
                    field: simple_field_ref_(1usize, "label"),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::String,
                    value: EncodeValue::String(&value.label_),
                },
                _ => EncodeAction::WriteStructEnd,
            },
            InnerEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (InnerEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = InnerEncodeState::Fields;
            }
            (InnerEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (InnerEncodeState::Fields, EncodeAck::StructEnd) => {
                self.state_ = InnerEncodeState::Done;
            }
            _ => {}
        }
    }
}

/// `Outer` 的编码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OuterEncodeState {
    Start,
    Fields,
    InnerActive,
    InnerEnd,
    End,
    Done,
}

/// `Outer` 的 generator（`inner` 委托子机）。
struct OuterGen<'v> {
    value_: &'v Outer,
    state_: OuterEncodeState,
    cursor_: usize,
    inner_gen_: Option<InnerGen<'v>>,
}

impl<'v> OuterGen<'v> {
    fn new_(value: &'v Outer) -> Self {
        OuterGen {
            value_: value,
            state_: OuterEncodeState::Start,
            cursor_: 0usize,
            inner_gen_: None,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for OuterGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v Outer = self.value_;
        match self.state_ {
            OuterEncodeState::Start => EncodeAction::WriteStructBegin {
                count: 2usize,
                key_width: Self::TAG_WIDTH,
            },
            OuterEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: simple_field_ref_(0usize, "id"),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(value.id_),
                },
                1usize => EncodeAction::WriteFieldBegin {
                    field: simple_field_ref_(1usize, "inner"),
                    key_width: Self::TAG_WIDTH,
                },
                _ => EncodeAction::WriteStructEnd,
            },
            OuterEncodeState::InnerActive => {
                let action = match self.inner_gen_.as_mut() {
                    Some(child) => child.next(),
                    None => return EncodeAction::Done,
                };
                if action != EncodeAction::Done {
                    action
                } else {
                    self.state_ = OuterEncodeState::InnerEnd;
                    EncodeAction::WriteFieldEnd
                }
            }
            OuterEncodeState::InnerEnd => EncodeAction::WriteFieldEnd,
            OuterEncodeState::End => EncodeAction::WriteStructEnd,
            OuterEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (OuterEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = OuterEncodeState::Fields;
            }
            (OuterEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (OuterEncodeState::Fields, EncodeAck::FieldBegin) => {
                let value: &'v Outer = self.value_;
                self.inner_gen_ = Some(InnerGen::new_(&value.inner_));
                self.state_ = OuterEncodeState::InnerActive;
            }
            (OuterEncodeState::InnerActive, ack) => {
                if let Some(child) = self.inner_gen_.as_mut() {
                    child.ack(ack);
                }
            }
            (OuterEncodeState::InnerEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = 2usize;
                self.state_ = OuterEncodeState::End;
            }
            (OuterEncodeState::End, EncodeAck::StructEnd) => {
                self.state_ = OuterEncodeState::Done;
            }
            _ => {}
        }
    }
}

/// 嵌套样本的期望 wire。
fn wire_nested_() -> Vec<u8> {
    br#"{"id":1,"inner":{"code":2,"label":"x"}}"#.to_vec()
}

/// 验证嵌套对象有效消息的 1 字节 sync/async 往返与逐字节 wire。
/// Verify a valid nested-object message through 1-byte sync/async.
///
/// - 目标 / Goal：`Outer{id,inner:Inner}` 的 JSON 编码/解码在 1 字节窗口下
///   正确（子对象由 A 风格子机组合）。
///   / `Outer{id,inner:Inner}` encodes/decodes correctly through 1-byte windows
///   (the nested object is composed with an A-style child machine).
/// - 手段 / Method：`OuterGen`/`OuterParser` 做 sync 编码 + sync/async 解码。
///   / Run sync encode plus sync/async decode with `OuterGen`/`OuterParser`.
/// - 判定 / Criteria：wire 逐字节等于 `{"id":1,"inner":{"code":2,"label":"x"}}`；
///   sync/async 解码输出等于样本。
///   / Wire equals `{"id":1,"inner":{"code":2,"label":"x"}}`; sync/async outputs
///   equal the sample.
#[test]
fn nested_object_roundtrip_() {
    let config = compact_config_();
    let sample = Outer {
        id_: 1u64,
        inner_: Inner {
            code_: 2u64,
            label_: AbsString::from("x"),
        },
    };
    let mut generator = OuterGen::new_(&sample);
    let wire = encode_sync_generic_(&mut generator, &config).expect("嵌套同步编码不应失败");
    assert_eq!(wire, wire_nested_());
    let decoded =
        decode_sync_generic_(OuterParser::new_(), &wire, &config).expect("嵌套 sync 解码不应失败");
    assert_eq!(decoded, sample);
    let async_decoded = decode_async_generic_output_(OuterParser::new_(), &wire, &config)
        .expect("嵌套 async 解码不应失败");
    assert_eq!(async_decoded, sample);
}

// -- Unicode 转义 ------------------------------------------------------------

/// 验证字符串值中的 `\u0041` 转义被解码为 `A`。
/// Verify `\u0041` in a string value decodes to `A`.
///
/// - 目标 / Goal：json_denco `StrDecoder` 的 sink 路径支持 `\uXXXX`；字符串值
///   `"\u0041"` 解出 `"A"`，不再报 `UnsupportedEscape`。
///   / The json_denco `StrDecoder` sink path supports `\uXXXX`; the value
///   `"\u0041"` decodes to `"A"` instead of reporting `UnsupportedEscape`.
/// - 手段 / Method：wire 为 `{"id":1,"title":"\u0041",...}`，1 字节 sync 解码。
///   / Decode `{"id":1,"title":"\u0041",...}` through a 1-byte window.
/// - 判定 / Criteria：解码成功且 `title == "A"`，其余字段与样本一致。
///   / Decoding succeeds with `title == "A"` and the other fields equal to the
///   sample.
#[test]
fn unicode_escape_decodes_() {
    let bytes = br#"{"id":1,"title":"\u0041","tags":[],"kind":["Unit",null]}"#;
    let config = compact_config_();
    let decoded = decode_sync_generic_(MessageParser::new_(&config), bytes, &config)
        .expect("\\u0041 应能解出 A");
    let expected = Message {
        id_: 1u64,
        title_: AbsString::from("A"),
        tags_: Vec::new(),
        kind_: Kind::Unit,
        opt_: None,
    };
    assert_eq!(decoded, expected);
}

// -- 异步错误路径 ------------------------------------------------------------

/// 验证未知 variant / 语法错误在真实异步驱动下的错误与同步一致。
/// Verify unknown-variant / syntax errors match sync under real async.
///
/// - 目标 / Goal：同一错误 wire 经 1 字节 demand 异步驱动时，错误类别与
///   `read`/`sum` 与同步一致。
///   / The same error wire through the 1-byte async driver yields the same error
///   kind and `read`/`sum` as sync.
/// - 手段 / Method：未知 variant wire 与缺逗号 wire 分别跑 sync 与 async 错误
///   路径并比较。
///   / Run the unknown-variant and missing-comma wires through sync and async
///   error paths and compare.
/// - 判定 / Criteria：两种驱动的 `kind()`/`read()`/`sum()` 全相等。
///   / `kind()`, `read()` and `sum()` are equal between both drivers.
#[test]
fn async_error_matches_sync_() {
    let config = compact_config_();
    for wire in [
        &br#"{"id":1,"title":"hi","tags":[],"kind":["Nope",null]}"#[..],
        &br#"{"id":1"title":"hi"}"#[..],
    ] {
        let sync_error = match decode_sync_bytes_(wire, &config) {
            Err(DecodeFailure::Machine(error)) => error,
            other => panic!("同步解码应失败，实际 {other:?}"),
        };
        let async_error = match decode_async_error_(MessageParser::new_(&config), wire, &config) {
            AsyncDecodeFailure::Machine(error) => error,
            other => panic!("异步解码应失败，实际 {other:?}"),
        };
        assert_eq!(async_error.kind(), sync_error.kind());
        assert_eq!(async_error.read(), sync_error.read());
        assert_eq!(async_error.sum(), sync_error.sum());
    }
}

// -- SkipValue 边界 ----------------------------------------------------------

/// 验证未知字段值为负数/指数数字与转义字符串时的宽松跳过。
/// Verify permissive skipping of negative/exponent numbers and escaped strings.
///
/// - 目标 / Goal：JSON 数字字符集（`-1.5e3`）与字符串转义（`"a\"b"`）的未知
///   字段值被 `SkipValue` 完整跳过，后续已知字段正常解码。
///   / Unknown values using the number charset (`-1.5e3`) and string escapes
///   (`"a\"b"`) are skipped completely and known fields still decode.
/// - 手段 / Method：在 id 与 title 之间插入 `"extra":-1.5e3` 与
///   `"extra":"a\"b"` 两种 wire，用 `unknown=Skip` 配置做 1 字节 sync 解码。
///   / Insert `"extra":-1.5e3` and `"extra":"a\"b"` between id and title and
///   decode with `unknown=Skip` through a 1-byte window.
/// - 判定 / Criteria：两种 wire 的解码输出都等于 4 字段样本。
///   / Both wires decode to the 4-field sample.
#[test]
fn unknown_field_skip_edges_() {
    let config = policy_config_(
        OrderPolicy::Any,
        UnknownPolicy::Skip,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    for wire in [
        &br#"{"id":1,"extra":-1.5e3,"title":"hi","tags":["a","b"],"kind":["Unit",null]}"#[..],
        &br#"{"id":1,"extra":"a\"b","title":"hi","tags":["a","b"],"kind":["Unit",null]}"#[..],
    ] {
        let decoded = decode_sync_bytes_(wire, &config).expect("Skip 边界解码不应失败");
        assert_eq!(decoded, sample_unit_());
    }
}

// == 用户入口 wrapper（模拟 derive 输出） ======================================

impl Message {
    /// 模拟 derive 输出：构造解码器（生成物类型在测试模块内私有）。
    fn denco_decoder(config: &MessageConfig) -> impl TrMessageDecoder<Output = Self> {
        MessageParser::new_(&JsonFormatConfig::new(*config))
    }

    /// 模拟 derive 输出：构造编码器。
    fn denco_encoder(&self, _config: &MessageConfig) -> impl TrMessageEncoder<'_, Value = Self> {
        MessageGen::new_(self)
    }
}

/// 用用户入口 wrapper（`TrDecoder`）做 1 字节同步解码。
fn decode_sync_wrapper_<T, D>(mut decoder: D, bytes: &[u8]) -> Result<T, DecodeFailure>
where
    D: TrDecoder<T, Output = T, Error = JsonMessageDecodeError>,
{
    let mut consumed = 0usize;
    let outcome: Result<(), DecodeFailure> = {
        let mut machine = decoder.machine();
        let mut reader = BufReader::with_capacity(1usize, bytes);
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
    decoder
        .try_into_output()
        .map_err(|_| DecodeFailure::Contract)
}

/// 用户入口 wrapper 的异步解码核心（1 字节 demand）。
async fn decode_async_wrapper_core_<T, D, R, C>(
    decoder: &mut D,
    reader: &mut R,
    cancel: C,
) -> Result<(), AsyncDecodeFailure>
where
    D: TrDecoder<T, Output = T, Error = JsonMessageDecodeError>,
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
    <R as TrBuffTryRead<u8>>::Err: fmt::Display,
{
    let mut machine = decoder.machine();
    let mut st = machine.status().map_err(AsyncDecodeFailure::Machine)?;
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
                            break 'drive Err(AsyncDecodeFailure::Other(String::from(
                                "异步解码窗口契约失败",
                            )));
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
                            break 'drive Err(AsyncDecodeFailure::Other(String::from(
                                "异步解码窗口契约失败",
                            )));
                        }
                        let _ = manual.commit(read);
                        break 'drive Err(AsyncDecodeFailure::Machine(error));
                    }
                }
            }
            if fed > 0usize
                && consumed == 0usize
                && matches!(st, DecodeMachineStatus::Progress { .. })
            {
                break 'drive Err(AsyncDecodeFailure::Other(String::from(
                    "异步解码窗口契约失败",
                )));
            }
        }
        if let Some(error) = x.pick_right()
            && error.err_tag().should_terminate()
            && matches!(st, DecodeMachineStatus::Progress { .. })
        {
            break 'drive Err(AsyncDecodeFailure::Other(format!(
                "异步解码设备错误：{error:?}"
            )));
        }
    }
}

/// 用用户入口 wrapper 做真实异步解码（1 字节 demand）。
fn decode_async_wrapper_<T, D>(mut decoder: D, bytes: &[u8]) -> Result<T, AsyncDecodeFailure>
where
    D: TrDecoder<T, Output = T, Error = JsonMessageDecodeError>,
{
    let mut reader = SliceBuffRead::new(bytes);
    block_on_(decode_async_wrapper_core_(
        &mut decoder,
        &mut reader,
        NonCancellableToken::new(),
    ))?;
    decoder
        .try_into_output()
        .map_err(|_| AsyncDecodeFailure::Other(String::from("协议未完成")))
}

/// 用用户入口 wrapper（`TrEncoder`）做 1 字节同步编码。
fn encode_sync_wrapper_<T, E>(mut encoder: E) -> Result<Vec<u8>, E::Error>
where
    E: TrEncoder<T>,
{
    let mut machine = encoder.machine();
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

/// 用户入口 wrapper 的异步编码核心（1 字节 demand）。
async fn encode_async_wrapper_core_<T, E, W, C>(
    encoder: &mut E,
    writer: &mut W,
    cancel: C,
) -> Result<usize, String>
where
    E: TrEncoder<T>,
    E::Error: fmt::Debug,
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
    <W as TrBuffTryWrite<u8>>::Err: fmt::Display,
{
    let mut machine = encoder.machine();
    let mut st = machine.status().map_err(|error| format!("{error:?}"))?;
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
                    // 沿用基线 driver 的异步编码写入方式（`MaybeUninit` 契约）。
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
                            return Err(format!("异步编码失败：{error:?}"));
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

/// 用用户入口 wrapper 做真实异步编码（1 字节 demand）。
fn encode_async_wrapper_<T, E>(encoder: &mut E) -> Result<Vec<u8>, String>
where
    E: TrEncoder<T>,
    E::Error: fmt::Debug,
{
    let mut buf = [0u8; 512usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(encode_async_wrapper_core_(
        encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))?;
    Ok(buf[..sum].to_vec())
}

// == 用户入口测试 ============================================================

/// 验证 derive 用户入口（`JsonDecoder`）的 1 字节 sync/async 解码。
/// Verify the derive user entry (`JsonDecoder`) through 1-byte sync/async decode.
///
/// - 目标 / Goal：模拟 derive 的 inherent 方法返回 `impl TrMessageDecoder<Output =
///   Message>`，交给 `JsonDecoder` 后由 blanket `TrDecoder<Message>` 驱动；用户不
///   需要命名生成物，也不需要 `TrDecoder<Message>` turbofish。
///   / The simulated derive inherent method returns
///   `impl TrMessageDecoder<Output = Message>`; `JsonDecoder` provides a blanket
///   `TrDecoder<Message>`; users name neither the generated type nor the
///   `TrDecoder<Message>` turbofish.
/// - 手段 / Method：用 `JsonDecoder::new(Message::denco_decoder(...), config)` 分别
///   跑 1 字节 sync 与真实 async 解码。
///   / Decode through `JsonDecoder::new(Message::denco_decoder(...), config)` with
///   1-byte sync and real async drivers.
/// - 判定 / Criteria：两种驱动都解出 `sample_unit_()`。
///   / Both drivers decode to `sample_unit_()`.
#[test]
fn user_entry_decode_roundtrip_() {
    let config = compact_config_();
    let wire = wire_unit_();

    let decoder = JsonDecoder::new(Message::denco_decoder(&config.message), config);
    let decoded: Message = decode_sync_wrapper_(decoder, &wire).expect("wrapper sync 解码不应失败");
    assert_eq!(decoded, sample_unit_());

    let decoder = JsonDecoder::new(Message::denco_decoder(&config.message), config);
    let async_decoded: Message =
        decode_async_wrapper_(decoder, &wire).expect("wrapper async 解码不应失败");
    assert_eq!(async_decoded, sample_unit_());
}

/// 验证 derive 用户入口（`JsonEncoder`）的编码与 raw 机器逐字节一致。
/// Verify the derive user entry (`JsonEncoder`) produces the same bytes as the
/// raw machine.
///
/// - 目标 / Goal：模拟 derive 的 `denco_encoder` 返回 `impl TrMessageEncoder<'_>`，
///   交给 `JsonEncoder` 后编码结果与 raw `JsonMessageEncoder` 路径完全一致；编码
///   侧在 driver 调用点给一次 `T = Message` 锚点。
///   / The simulated derive `denco_encoder` returns
///   `impl TrMessageEncoder<'_>`; `JsonEncoder` output equals the raw machine path;
///   the encode driver takes a single `T = Message` anchor.
/// - 手段 / Method：对同一 `sample_unit_()` 分别走 raw 编码与 wrapper 编码
///   （1 字节 sync + 真实 async），逐字节比较。
///   / Encode `sample_unit_()` through the raw and wrapper paths (1-byte sync and
///   real async) and compare bytes.
/// - 判定 / Criteria：wrapper sync/async 字节都等于 raw 编码字节。
///   / Wrapper sync/async bytes both equal the raw encoding bytes.
#[test]
fn user_entry_encode_matches_raw_() {
    let config = compact_config_();
    let sample = sample_unit_();
    let raw_sync = encode_sync_bytes_(&sample, &config).expect("raw 同步编码不应失败");
    let raw_async = encode_async_bytes_(&sample, &config).expect("raw 异步编码不应失败");

    let encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let wrapper_sync =
        encode_sync_wrapper_::<Message, _>(encoder).expect("wrapper 同步编码不应失败");
    assert_eq!(wrapper_sync, raw_sync);

    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let wrapper_async =
        encode_async_wrapper_::<Message, _>(&mut encoder).expect("wrapper 异步编码不应失败");
    assert_eq!(wrapper_async, raw_async);
}

// == 容器型 Option 的析取语义（NeedStructBeginOrNull / NeedSeqBeginOrNull） =====

/// 与现有 `Message` 分开的容器 Option 样本。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ContainerInner {
    code_: u64,
    label_: AbsString<Global>,
}

/// 带容器型 Option 字段的样本。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ContainerMsg {
    id_: u64,
    inner_: Option<ContainerInner>,
    nums_: Option<Vec<u64>>,
}

/// `ContainerInner` 的解码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerInnerDecodeState {
    Start,
    Fields,
    CodeValue,
    LabelValue,
    Done,
}

/// `ContainerInner` 的 parser（JSON 对象，字段按 Name 匹配）。
#[derive(Debug)]
struct ContainerInnerParser {
    state_: ContainerInnerDecodeState,
    code_: Option<u64>,
    label_: Option<AbsString<Global>>,
    output_: Option<ContainerInner>,
}

impl ContainerInnerParser {
    fn new_() -> Self {
        ContainerInnerParser {
            state_: ContainerInnerDecodeState::Start,
            code_: None,
            label_: None,
            output_: None,
        }
    }
}

impl TrMessageDecoder for ContainerInnerParser {
    type Output = ContainerInner;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (ContainerInnerDecodeState::Start, TokenEvent::StructBegin { .. }) => {
                self.state_ = ContainerInnerDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (ContainerInnerDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Name(name))) => {
                match name {
                    "code" => {
                        self.state_ = ContainerInnerDecodeState::CodeValue;
                        Ok(DecodeAction::NeedValue {
                            kind: TokenKind::U64,
                        })
                    }
                    "label" => {
                        self.state_ = ContainerInnerDecodeState::LabelValue;
                        Ok(DecodeAction::NeedValue {
                            kind: TokenKind::String,
                        })
                    }
                    _ => Err(TrMessageError::UnknownField),
                }
            }
            (
                ContainerInnerDecodeState::CodeValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.code_ = Some(value);
                self.state_ = ContainerInnerDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                ContainerInnerDecodeState::LabelValue,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
            ) => {
                self.label_ = Some(AbsString::from_str_in(text, Global));
                self.state_ = ContainerInnerDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (ContainerInnerDecodeState::Fields, TokenEvent::StructEnd) => {
                let code = self.code_.take().ok_or(TrMessageError::MissingField)?;
                let label = self.label_.take().ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(ContainerInner {
                    code_: code,
                    label_: label,
                });
                self.state_ = ContainerInnerDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<ContainerInner, Self> {
        match self.output_ {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `ContainerMsg` 的解码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerMsgDecodeState {
    Start,
    Fields,
    IdValue,
    InnerOrNull,
    NumsOrNull,
    InnerActive,
    NumsActive,
    Done,
}

/// `ContainerMsg` 的 parser：容器型 Option 字段返回 `...OrNull` 动作。
#[derive(Debug)]
struct ContainerMsgParser {
    state_: ContainerMsgDecodeState,
    id_: Option<u64>,
    inner_parser_: Option<ContainerInnerParser>,
    inner_: Option<ContainerInner>,
    nums_: Option<Vec<u64>>,
    output_: Option<ContainerMsg>,
}

impl ContainerMsgParser {
    fn new_() -> Self {
        ContainerMsgParser {
            state_: ContainerMsgDecodeState::Start,
            id_: None,
            inner_parser_: None,
            inner_: None,
            nums_: None,
            output_: None,
        }
    }

    /// 字段值完成后的公共收尾。
    fn after_value_(&mut self) -> DecodeAction {
        self.state_ = ContainerMsgDecodeState::Fields;
        DecodeAction::NeedFieldOrEnd
    }
}

impl TrMessageDecoder for ContainerMsgParser {
    type Output = ContainerMsg;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (ContainerMsgDecodeState::Start, TokenEvent::StructBegin { .. }) => {
                self.state_ = ContainerMsgDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (ContainerMsgDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Name(name))) => {
                match name {
                    "id" => {
                        self.state_ = ContainerMsgDecodeState::IdValue;
                        Ok(DecodeAction::NeedValue {
                            kind: TokenKind::U64,
                        })
                    }
                    "inner" => {
                        self.state_ = ContainerMsgDecodeState::InnerOrNull;
                        Ok(DecodeAction::NeedStructBeginOrNull {
                            key_width: Self::TAG_WIDTH,
                        })
                    }
                    "nums" => {
                        self.state_ = ContainerMsgDecodeState::NumsOrNull;
                        Ok(DecodeAction::NeedSeqBeginOrNull)
                    }
                    _ => Err(TrMessageError::UnknownField),
                }
            }
            (
                ContainerMsgDecodeState::IdValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                Ok(self.after_value_())
            }
            (ContainerMsgDecodeState::InnerOrNull, TokenEvent::Null) => {
                self.inner_ = None;
                Ok(self.after_value_())
            }
            (ContainerMsgDecodeState::InnerOrNull, TokenEvent::StructBegin { count }) => {
                let mut child = ContainerInnerParser::new_();
                let action = child.on_event(TokenEvent::StructBegin { count })?;
                self.inner_parser_ = Some(child);
                self.state_ = ContainerMsgDecodeState::InnerActive;
                Ok(action)
            }
            (ContainerMsgDecodeState::InnerActive, event) => {
                let child = self
                    .inner_parser_
                    .as_mut()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let action = child.on_event(event)?;
                if action != DecodeAction::Done {
                    return Ok(action);
                }
                let child = self
                    .inner_parser_
                    .take()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                self.inner_ = Some(child.finish().map_err(|_| TrMessageError::MissingField)?);
                Ok(self.after_value_())
            }
            (ContainerMsgDecodeState::NumsOrNull, TokenEvent::Null) => {
                self.nums_ = None;
                Ok(self.after_value_())
            }
            (ContainerMsgDecodeState::NumsOrNull, TokenEvent::SeqBegin { .. }) => {
                self.state_ = ContainerMsgDecodeState::NumsActive;
                self.nums_ = Some(Vec::new());
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U64),
                    allow_null: false,
                })
            }
            (
                ContainerMsgDecodeState::NumsActive,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                if let Some(nums) = self.nums_.as_mut() {
                    nums.push(value);
                }
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U64),
                    allow_null: false,
                })
            }
            (ContainerMsgDecodeState::NumsActive, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            (ContainerMsgDecodeState::Fields, TokenEvent::StructEnd) => {
                let id = self.id_.take().ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(ContainerMsg {
                    id_: id,
                    inner_: self.inner_.take(),
                    nums_: self.nums_.take(),
                });
                self.state_ = ContainerMsgDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<ContainerMsg, Self> {
        match self.output_ {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `ContainerInner` 的编码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerInnerEncodeState {
    Start,
    Fields,
    Done,
}

/// `ContainerInner` 的 generator。
struct ContainerInnerGen<'v> {
    value_: &'v ContainerInner,
    state_: ContainerInnerEncodeState,
    cursor_: usize,
}

impl<'v> ContainerInnerGen<'v> {
    fn new_(value: &'v ContainerInner) -> Self {
        ContainerInnerGen {
            value_: value,
            state_: ContainerInnerEncodeState::Start,
            cursor_: 0usize,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for ContainerInnerGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v ContainerInner = self.value_;
        match self.state_ {
            ContainerInnerEncodeState::Start => EncodeAction::WriteStructBegin {
                count: 2usize,
                key_width: Self::TAG_WIDTH,
            },
            ContainerInnerEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: FieldRef {
                        index: 0usize,
                        name: "code",
                        tag: 0u32,
                    },
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(value.code_),
                },
                1usize => EncodeAction::WriteField {
                    field: FieldRef {
                        index: 1usize,
                        name: "label",
                        tag: 1u32,
                    },
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::String,
                    value: EncodeValue::String(&value.label_),
                },
                _ => EncodeAction::WriteStructEnd,
            },
            ContainerInnerEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (ContainerInnerEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = ContainerInnerEncodeState::Fields;
            }
            (ContainerInnerEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (ContainerInnerEncodeState::Fields, EncodeAck::StructEnd) => {
                self.state_ = ContainerInnerEncodeState::Done;
            }
            _ => {}
        }
    }
}

/// `ContainerMsg` 的编码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerMsgEncodeState {
    Start,
    Fields,
    InnerActive,
    InnerEnd,
    NumsBegin,
    NumsActive,
    NumsEnd,
    End,
    Done,
}

/// `ContainerMsg` 的 generator：None 时按 `null_repr_` 写 `null` 或省略字段。
struct ContainerMsgGen<'v> {
    value_: &'v ContainerMsg,
    null_repr_: bool,
    state_: ContainerMsgEncodeState,
    cursor_: usize,
    nums_index_: usize,
    inner_gen_: Option<ContainerInnerGen<'v>>,
}

impl<'v> ContainerMsgGen<'v> {
    fn new_(value: &'v ContainerMsg, null_repr: bool) -> Self {
        ContainerMsgGen {
            value_: value,
            null_repr_: null_repr,
            state_: ContainerMsgEncodeState::Start,
            cursor_: 0usize,
            nums_index_: 0usize,
            inner_gen_: None,
        }
    }

    /// 当前字段是否要写（Absent 且 None 时省略）。
    fn present_(&self, some: bool) -> bool {
        some || self.null_repr_
    }
}

impl<'v> TrMessageEncoder<'v> for ContainerMsgGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v ContainerMsg = self.value_;
        match self.state_ {
            ContainerMsgEncodeState::Start => {
                let count = 1usize
                    + usize::from(self.present_(value.inner_.is_some()))
                    + usize::from(self.present_(value.nums_.is_some()));
                EncodeAction::WriteStructBegin {
                    count,
                    key_width: Self::TAG_WIDTH,
                }
            }
            ContainerMsgEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: FieldRef {
                        index: 0usize,
                        name: "id",
                        tag: 0u32,
                    },
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(value.id_),
                },
                1usize => match value.inner_.as_ref() {
                    Some(_) => EncodeAction::WriteFieldBegin {
                        field: FieldRef {
                            index: 1usize,
                            name: "inner",
                            tag: 1u32,
                        },
                        key_width: Self::TAG_WIDTH,
                    },
                    None => {
                        if self.null_repr_ {
                            EncodeAction::WriteField {
                                field: FieldRef {
                                    index: 1usize,
                                    name: "inner",
                                    tag: 1u32,
                                },
                                key_width: Self::TAG_WIDTH,
                                kind: TokenKind::Unit,
                                value: EncodeValue::Null,
                            }
                        } else {
                            self.cursor_ = 2usize;
                            self.next()
                        }
                    }
                },
                2usize => match value.nums_.as_ref() {
                    Some(_) => EncodeAction::WriteFieldBegin {
                        field: FieldRef {
                            index: 2usize,
                            name: "nums",
                            tag: 2u32,
                        },
                        key_width: Self::TAG_WIDTH,
                    },
                    None => {
                        if self.null_repr_ {
                            EncodeAction::WriteField {
                                field: FieldRef {
                                    index: 2usize,
                                    name: "nums",
                                    tag: 2u32,
                                },
                                key_width: Self::TAG_WIDTH,
                                kind: TokenKind::Unit,
                                value: EncodeValue::Null,
                            }
                        } else {
                            self.cursor_ = 3usize;
                            self.next()
                        }
                    }
                },
                _ => {
                    self.state_ = ContainerMsgEncodeState::End;
                    EncodeAction::WriteStructEnd
                }
            },
            ContainerMsgEncodeState::InnerActive => {
                let action = match self.inner_gen_.as_mut() {
                    Some(child) => child.next(),
                    None => return EncodeAction::Done,
                };
                if action != EncodeAction::Done {
                    action
                } else {
                    self.state_ = ContainerMsgEncodeState::InnerEnd;
                    EncodeAction::WriteFieldEnd
                }
            }
            ContainerMsgEncodeState::InnerEnd => EncodeAction::WriteFieldEnd,
            ContainerMsgEncodeState::NumsBegin => {
                let nums = match value.nums_.as_ref() {
                    Some(nums) => nums,
                    None => return EncodeAction::Done,
                };
                EncodeAction::WriteSeqBegin { count: nums.len() }
            }
            ContainerMsgEncodeState::NumsActive => {
                let nums = match value.nums_.as_ref() {
                    Some(nums) => nums,
                    None => return EncodeAction::Done,
                };
                if self.nums_index_ < nums.len() {
                    EncodeAction::WriteValue {
                        kind: TokenKind::U64,
                        value: EncodeValue::U64(nums[self.nums_index_]),
                    }
                } else {
                    self.state_ = ContainerMsgEncodeState::NumsEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            ContainerMsgEncodeState::NumsEnd => EncodeAction::WriteFieldEnd,
            ContainerMsgEncodeState::End => EncodeAction::WriteStructEnd,
            ContainerMsgEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (ContainerMsgEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = ContainerMsgEncodeState::Fields;
            }
            (ContainerMsgEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (ContainerMsgEncodeState::Fields, EncodeAck::FieldBegin) => match self.cursor_ {
                1usize => {
                    let value: &'v ContainerMsg = self.value_;
                    if let Some(inner) = value.inner_.as_ref() {
                        self.inner_gen_ = Some(ContainerInnerGen::new_(inner));
                    }
                    self.state_ = ContainerMsgEncodeState::InnerActive;
                }
                2usize => {
                    self.nums_index_ = 0usize;
                    self.state_ = ContainerMsgEncodeState::NumsBegin;
                }
                _ => {}
            },
            (ContainerMsgEncodeState::InnerActive, ack) => {
                if let Some(child) = self.inner_gen_.as_mut() {
                    child.ack(ack);
                }
            }
            (ContainerMsgEncodeState::InnerEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = 2usize;
                self.state_ = ContainerMsgEncodeState::Fields;
            }
            (ContainerMsgEncodeState::NumsBegin, EncodeAck::SeqBegin) => {
                self.state_ = ContainerMsgEncodeState::NumsActive;
            }
            (ContainerMsgEncodeState::NumsActive, EncodeAck::Value) => {
                self.nums_index_ += 1usize;
            }
            (ContainerMsgEncodeState::NumsActive, EncodeAck::SeqEnd) => {
                self.state_ = ContainerMsgEncodeState::NumsEnd;
            }
            (ContainerMsgEncodeState::NumsEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = 3usize;
                self.state_ = ContainerMsgEncodeState::Fields;
            }
            (ContainerMsgEncodeState::End, EncodeAck::StructEnd) => {
                self.state_ = ContainerMsgEncodeState::Done;
            }
            _ => {}
        }
    }
}

/// 容器 Option 样本的期望 wire（JSON 对象）。
fn wire_container_msg_(
    null_repr: bool,
    id: u64,
    inner: Option<(u64, &str)>,
    nums: Option<&[u64]>,
) -> Vec<u8> {
    let mut out = String::new();
    out.push_str("{\"id\":");
    out.push_str(id.to_string().as_str());
    if inner.is_some() || null_repr {
        out.push_str(",\"inner\":");
        match inner {
            Some((code, label)) => {
                out.push_str(format!("{{\"code\":{code},\"label\":\"{label}\"}}").as_str());
            }
            None => out.push_str("null"),
        }
    }
    if nums.is_some() || null_repr {
        out.push_str(",\"nums\":");
        match nums {
            Some(nums) => {
                out.push('[');
                for (index, value) in nums.iter().enumerate() {
                    if index > 0usize {
                        out.push(',');
                    }
                    out.push_str(value.to_string().as_str());
                }
                out.push(']');
            }
            None => out.push_str("null"),
        }
    }
    out.push('}');
    out.into_bytes()
}

/// 验证容器型 Option 的显式 null 析取（JSON 产品机）。
/// Verify the explicit-null disjunction for container `Option`s (JSON machine).
///
/// - 目标 / Goal：`Option<Inner>` / `Option<Vec<u64>>` 为 `None` 时用
///   `NeedStructBeginOrNull`/`NeedSeqBeginOrNull` 跨 feed 匹配 `null` 并收到
///   `TokenEvent::Null`；`Some` 时走正常对象/数组路径。
///   / `None` uses the OrNull actions to match `null` across feeds and deliver
///   `TokenEvent::Null`; `Some` takes the normal object/array path.
/// - 手段 / Method：两种样本（全 None / 全 Some）经 `ContainerMsgParser`/
///   `ContainerMsgGen`，1 字节 sync + 真实 async 往返，并与手写 wire 比较。
///   / Two samples (all-none / all-some) round-trip through
///   `ContainerMsgParser`/`ContainerMsgGen` with 1-byte sync and real async,
///   compared against hand-written wire.
/// - 判定 / Criteria：编码字节逐字节等于手写 wire；sync/async 解码等于样本。
///   / Encoded bytes equal the wire byte-for-byte; sync/async decode equals the
///   samples.
#[test]
fn container_option_null_roundtrip_() {
    let config = policy_config_(
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
        OptionRepr::Null,
    );
    let samples = [
        (
            ContainerMsg {
                id_: 1u64,
                inner_: None,
                nums_: None,
            },
            wire_container_msg_(true, 1u64, None, None),
        ),
        (
            ContainerMsg {
                id_: 1u64,
                inner_: Some(ContainerInner {
                    code_: 2u64,
                    label_: AbsString::from("x"),
                }),
                nums_: Some(vec![1u64, 2u64]),
            },
            wire_container_msg_(true, 1u64, Some((2u64, "x")), Some(&[1u64, 2u64])),
        ),
    ];
    for (sample, expected) in samples {
        let mut generator = ContainerMsgGen::new_(&sample, true);
        let wire =
            encode_sync_generic_(&mut generator, &config).expect("容器 null 同步编码不应失败");
        assert_eq!(wire, expected);
        let decoded = decode_sync_generic_(ContainerMsgParser::new_(), &wire, &config)
            .expect("容器 null 同步解码不应失败");
        assert_eq!(decoded, sample);
        let async_decoded =
            decode_async_generic_output_(ContainerMsgParser::new_(), &wire, &config)
                .expect("容器 null 异步解码不应失败");
        assert_eq!(async_decoded, sample);
        let mut async_generator = ContainerMsgGen::new_(&sample, true);
        let async_wire = encode_async_generic_bytes_(&mut async_generator, &config)
            .expect("容器 null 异步编码不应失败");
        assert_eq!(async_wire, expected);
    }
}

/// 验证 `OptionRepr::Absent` 下容器型 Option 的既有行为不变。
/// Verify `OptionRepr::Absent` keeps the existing container-Option behavior.
///
/// - 目标 / Goal：Absent 下 `None` 字段不出现在 wire（不触发 OrNull 动作），
///   `Some` 字段仍可正常出现并解码。
///   / Under Absent, `None` fields are omitted (no OrNull action) while `Some`
///   fields still appear and decode.
/// - 手段 / Method：同一 parser/gen（`null_repr=false`）对全 None、全 Some 两种
///   样本做 1 字节 sync 往返与手写 wire 比较。
///   / The same parser/gen (`null_repr=false`) runs 1-byte sync round-trips for
///   all-none and all-some samples against hand-written wire.
/// - 判定 / Criteria：全 None 的 wire 只有 `id` 字段；两种样本解码等于输入。
///   / The all-none wire contains only `id`; both decode back to the samples.
#[test]
fn container_option_absent_unaffected_() {
    let config = policy_config_(
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    let none_sample = ContainerMsg {
        id_: 1u64,
        inner_: None,
        nums_: None,
    };
    let none_wire = wire_container_msg_(false, 1u64, None, None);
    let decoded = decode_sync_generic_(ContainerMsgParser::new_(), &none_wire, &config)
        .expect("Absent 同步解码不应失败");
    assert_eq!(decoded, none_sample);
    let mut generator = ContainerMsgGen::new_(&none_sample, false);
    let wire = encode_sync_generic_(&mut generator, &config).expect("Absent 同步编码不应失败");
    assert_eq!(wire, none_wire);

    let some_sample = ContainerMsg {
        id_: 1u64,
        inner_: Some(ContainerInner {
            code_: 2u64,
            label_: AbsString::from("x"),
        }),
        nums_: Some(vec![1u64, 2u64]),
    };
    let some_wire = wire_container_msg_(false, 1u64, Some((2u64, "x")), Some(&[1u64, 2u64]));
    let decoded = decode_sync_generic_(ContainerMsgParser::new_(), &some_wire, &config)
        .expect("Absent some 同步解码不应失败");
    assert_eq!(decoded, some_sample);
}

// == 元素位置 Option（Vec<Option<T>>，allow_null） =============================

/// 元素位置 Option 样本。
#[derive(Clone, Debug, PartialEq, Eq)]
struct OptElems {
    id_: u64,
    nums_: Vec<Option<u64>>,
    names_: Vec<Option<AbsString<Global>>>,
}

/// `OptElems` 的解码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptElemsDecodeState {
    Start,
    Fields,
    IdValue,
    NumsBegin,
    NumsElem,
    NamesBegin,
    NamesElem,
    Done,
}

/// `OptElems` 的 parser：元素状态返回 `allow_null = true` 的 `NeedElemOrEnd`。
#[derive(Debug)]
struct OptElemsParser {
    state_: OptElemsDecodeState,
    id_: Option<u64>,
    nums_: Vec<Option<u64>>,
    names_: Vec<Option<AbsString<Global>>>,
    output_: Option<OptElems>,
}

impl OptElemsParser {
    fn new_() -> Self {
        OptElemsParser {
            state_: OptElemsDecodeState::Start,
            id_: None,
            nums_: Vec::new(),
            names_: Vec::new(),
            output_: None,
        }
    }

    /// 字段值完成后的公共收尾。
    fn after_value_(&mut self) -> DecodeAction {
        self.state_ = OptElemsDecodeState::Fields;
        DecodeAction::NeedFieldOrEnd
    }
}

impl TrMessageDecoder for OptElemsParser {
    type Output = OptElems;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (OptElemsDecodeState::Start, TokenEvent::StructBegin { .. }) => {
                self.state_ = OptElemsDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (OptElemsDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Name(name))) => match name
            {
                "id" => {
                    self.state_ = OptElemsDecodeState::IdValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
                "nums" => {
                    self.state_ = OptElemsDecodeState::NumsBegin;
                    Ok(DecodeAction::NeedSeqBegin)
                }
                "names" => {
                    self.state_ = OptElemsDecodeState::NamesBegin;
                    Ok(DecodeAction::NeedSeqBegin)
                }
                _ => Err(TrMessageError::UnknownField),
            },
            (
                OptElemsDecodeState::IdValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                Ok(self.after_value_())
            }
            (OptElemsDecodeState::NumsBegin, TokenEvent::SeqBegin { .. }) => {
                self.state_ = OptElemsDecodeState::NumsElem;
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U64),
                    allow_null: true,
                })
            }
            (
                OptElemsDecodeState::NumsElem,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.nums_.push(Some(value));
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U64),
                    allow_null: true,
                })
            }
            (
                OptElemsDecodeState::NumsElem,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::Null,
                },
            ) => {
                self.nums_.push(None);
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U64),
                    allow_null: true,
                })
            }
            (OptElemsDecodeState::NumsElem, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            (OptElemsDecodeState::NamesBegin, TokenEvent::SeqBegin { .. }) => {
                self.state_ = OptElemsDecodeState::NamesElem;
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::String),
                    allow_null: true,
                })
            }
            (
                OptElemsDecodeState::NamesElem,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
            ) => {
                self.names_.push(Some(AbsString::from_str_in(text, Global)));
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::String),
                    allow_null: true,
                })
            }
            (
                OptElemsDecodeState::NamesElem,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::Null,
                },
            ) => {
                self.names_.push(None);
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::String),
                    allow_null: true,
                })
            }
            (OptElemsDecodeState::NamesElem, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            (OptElemsDecodeState::Fields, TokenEvent::StructEnd) => {
                let id = self.id_.take().ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(OptElems {
                    id_: id,
                    nums_: core::mem::take(&mut self.nums_),
                    names_: core::mem::take(&mut self.names_),
                });
                self.state_ = OptElemsDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<OptElems, Self> {
        match self.output_ {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `OptElems` 的编码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptElemsEncodeState {
    Start,
    Fields,
    NumsBegin,
    NumsElem,
    NumsEnd,
    NamesBegin,
    NamesElem,
    NamesEnd,
    End,
    Done,
}

/// `OptElems` 的 generator：`None` 元素写 `null`。
struct OptElemsGen<'v> {
    value_: &'v OptElems,
    state_: OptElemsEncodeState,
    cursor_: usize,
    index_: usize,
}

impl<'v> OptElemsGen<'v> {
    fn new_(value: &'v OptElems) -> Self {
        OptElemsGen {
            value_: value,
            state_: OptElemsEncodeState::Start,
            cursor_: 0usize,
            index_: 0usize,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for OptElemsGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v OptElems = self.value_;
        match self.state_ {
            OptElemsEncodeState::Start => EncodeAction::WriteStructBegin {
                count: 3usize,
                key_width: Self::TAG_WIDTH,
            },
            OptElemsEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: FieldRef {
                        index: 0usize,
                        name: "id",
                        tag: 0u32,
                    },
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(value.id_),
                },
                1usize => EncodeAction::WriteFieldBegin {
                    field: FieldRef {
                        index: 1usize,
                        name: "nums",
                        tag: 1u32,
                    },
                    key_width: Self::TAG_WIDTH,
                },
                2usize => EncodeAction::WriteFieldBegin {
                    field: FieldRef {
                        index: 2usize,
                        name: "names",
                        tag: 2u32,
                    },
                    key_width: Self::TAG_WIDTH,
                },
                _ => {
                    self.state_ = OptElemsEncodeState::End;
                    EncodeAction::WriteStructEnd
                }
            },
            OptElemsEncodeState::NumsBegin => EncodeAction::WriteSeqBegin {
                count: value.nums_.len(),
            },
            OptElemsEncodeState::NumsElem => {
                if self.index_ < value.nums_.len() {
                    EncodeAction::WriteValue {
                        kind: TokenKind::U64,
                        value: match value.nums_[self.index_] {
                            Some(inner) => EncodeValue::U64(inner),
                            None => EncodeValue::Null,
                        },
                    }
                } else {
                    self.state_ = OptElemsEncodeState::NumsEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            OptElemsEncodeState::NumsEnd => EncodeAction::WriteFieldEnd,
            OptElemsEncodeState::NamesBegin => EncodeAction::WriteSeqBegin {
                count: value.names_.len(),
            },
            OptElemsEncodeState::NamesElem => {
                if self.index_ < value.names_.len() {
                    EncodeAction::WriteValue {
                        kind: TokenKind::String,
                        value: match &value.names_[self.index_] {
                            Some(inner) => EncodeValue::String(inner),
                            None => EncodeValue::Null,
                        },
                    }
                } else {
                    self.state_ = OptElemsEncodeState::NamesEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            OptElemsEncodeState::NamesEnd => EncodeAction::WriteFieldEnd,
            OptElemsEncodeState::End => EncodeAction::WriteStructEnd,
            OptElemsEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (OptElemsEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = OptElemsEncodeState::Fields;
            }
            (OptElemsEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (OptElemsEncodeState::Fields, EncodeAck::FieldBegin) => match self.cursor_ {
                1usize => {
                    self.index_ = 0usize;
                    self.state_ = OptElemsEncodeState::NumsBegin;
                }
                2usize => {
                    self.index_ = 0usize;
                    self.state_ = OptElemsEncodeState::NamesBegin;
                }
                _ => {}
            },
            (OptElemsEncodeState::NumsBegin, EncodeAck::SeqBegin) => {
                self.index_ = 0usize;
                self.state_ = OptElemsEncodeState::NumsElem;
            }
            (OptElemsEncodeState::NumsElem, EncodeAck::Value) => {
                self.index_ += 1usize;
            }
            (OptElemsEncodeState::NumsEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = 2usize;
                self.state_ = OptElemsEncodeState::Fields;
            }
            (OptElemsEncodeState::NamesBegin, EncodeAck::SeqBegin) => {
                self.index_ = 0usize;
                self.state_ = OptElemsEncodeState::NamesElem;
            }
            (OptElemsEncodeState::NamesElem, EncodeAck::Value) => {
                self.index_ += 1usize;
            }
            (OptElemsEncodeState::NamesEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = 3usize;
                self.state_ = OptElemsEncodeState::Fields;
            }
            (OptElemsEncodeState::End, EncodeAck::StructEnd) => {
                self.state_ = OptElemsEncodeState::Done;
            }
            _ => {}
        }
    }
}

/// 元素位置 Option 样本的期望 wire（JSON）。
fn wire_opt_elems_(id: u64, nums: &[Option<u64>], names: &[Option<&str>]) -> Vec<u8> {
    let mut out = String::new();
    out.push_str("{\"id\":");
    out.push_str(id.to_string().as_str());
    out.push_str(",\"nums\":[");
    for (index, value) in nums.iter().enumerate() {
        if index > 0usize {
            out.push(',');
        }
        match value {
            Some(inner) => out.push_str(inner.to_string().as_str()),
            None => out.push_str("null"),
        }
    }
    out.push_str("],\"names\":[");
    for (index, value) in names.iter().enumerate() {
        if index > 0usize {
            out.push(',');
        }
        match value {
            Some(inner) => out.push_str(format!("\"{inner}\"").as_str()),
            None => out.push_str("null"),
        }
    }
    out.push_str("]}");
    out.into_bytes()
}

/// 验证 `Vec<Option<u64>>` / `Vec<Option<String>>` 的 1 字节 sync/async 往返。
/// Verify `Vec<Option<u64>>` / `Vec<Option<String>>` through 1-byte sync/async.
///
/// - 目标 / Goal：元素状态用 `NeedElemOrEnd { allow_null: true }`，`Some` 解为
///   正常值、`null` 解为 `None`；编码侧 `None` 用
///   `WriteValue { kind: T, value: Null }` 写 `null`。
///   / Element state uses `NeedElemOrEnd { allow_null: true }`: `Some` decodes to a
///   value and `null` to `None`; encoding writes `null` via
///   `WriteValue { kind: T, value: Null }` for `None`.
/// - 手段 / Method：混合样本与空 Vec 样本，1 字节 sync + 真实 async 往返，并与
///   手写 wire 比较。
///   / Round-trip mixed and empty samples with 1-byte sync/async, compared against
///   hand-written wire.
/// - 判定 / Criteria：编码字节逐字节等于手写 wire；sync/async 解码等于样本。
///   / Encoded bytes equal the wire byte-for-byte; sync/async decode equals the
///   samples.
#[test]
fn vec_option_elements_roundtrip_() {
    let config = compact_config_();
    let samples = [
        (
            OptElems {
                id_: 1u64,
                nums_: vec![Some(1u64), None, Some(3u64)],
                names_: vec![None, Some(AbsString::from("a"))],
            },
            wire_opt_elems_(1u64, &[Some(1u64), None, Some(3u64)], &[None, Some("a")]),
        ),
        (
            OptElems {
                id_: 2u64,
                nums_: Vec::new(),
                names_: Vec::new(),
            },
            wire_opt_elems_(2u64, &[], &[]),
        ),
    ];
    for (sample, expected) in samples {
        let mut generator = OptElemsGen::new_(&sample);
        let wire =
            encode_sync_generic_(&mut generator, &config).expect("元素 Option 同步编码不应失败");
        assert_eq!(wire, expected);
        let decoded = decode_sync_generic_(OptElemsParser::new_(), &wire, &config)
            .expect("元素 Option 同步解码不应失败");
        assert_eq!(decoded, sample);
        let async_decoded = decode_async_generic_output_(OptElemsParser::new_(), &wire, &config)
            .expect("元素 Option 异步解码不应失败");
        assert_eq!(async_decoded, sample);
        let mut async_generator = OptElemsGen::new_(&sample);
        let async_wire = encode_async_generic_bytes_(&mut async_generator, &config)
            .expect("元素 Option 异步编码不应失败");
        assert_eq!(async_wire, expected);
    }
}

/// 验证全 `null` 元素数组的 1 字节 sync/async 往返。
/// Verify an all-`null` element array through 1-byte sync/async.
///
/// - 目标 / Goal：`nums = [None, None]` 编码为 `[null,null]`，解码回两个 `None`。
///   / `nums = [None, None]` encodes to `[null,null]` and decodes back to two
///   `None`s.
/// - 手段 / Method：固定样本，1 字节 sync 编码/解码 + 真实 async 解码。
///   / Fixed sample with 1-byte sync encode/decode plus real async decode.
/// - 判定 / Criteria：wire 逐字节相等；解码等于样本。
///   / Wire is byte-exact and decoded output equals the sample.
#[test]
fn vec_option_all_null_() {
    let config = compact_config_();
    let sample = OptElems {
        id_: 1u64,
        nums_: vec![None, None],
        names_: Vec::new(),
    };
    let expected = wire_opt_elems_(1u64, &[None, None], &[]);
    let mut generator = OptElemsGen::new_(&sample);
    let wire = encode_sync_generic_(&mut generator, &config).expect("全 null 同步编码不应失败");
    assert_eq!(wire, expected);
    let decoded = decode_sync_generic_(OptElemsParser::new_(), &wire, &config)
        .expect("全 null 同步解码不应失败");
    assert_eq!(decoded, sample);
    let async_decoded = decode_async_generic_output_(OptElemsParser::new_(), &wire, &config)
        .expect("全 null 异步解码不应失败");
    assert_eq!(async_decoded, sample);
}
/// `Map<u64, u64>` 解码 parser：交替读 key/value，验证 `NeedEntryOrEnd` 与
/// `MapEnd` 的计数推进。
#[derive(Debug)]
struct MapU64U64Parser {
    count_: Option<usize>,
    key_: Option<u64>,
    entries_: Vec<(u64, u64)>,
    output_: Option<Vec<(u64, u64)>>,
}

impl MapU64U64Parser {
    fn new_() -> Self {
        MapU64U64Parser {
            count_: None,
            key_: None,
            entries_: Vec::new(),
            output_: None,
        }
    }
}

impl TrMessageDecoder for MapU64U64Parser {
    type Output = Vec<(u64, u64)>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::MapBegin { count } => {
                self.count_ = count;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            TokenEvent::Value {
                kind: TokenKind::U64,
                value: ValueRef::U64(value),
            } => match self.key_.take() {
                None => {
                    self.key_ = Some(value);
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
                Some(key) => {
                    self.entries_.push((key, value));
                    Ok(DecodeAction::NeedEntryOrEnd {
                        key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                    })
                }
            },
            TokenEvent::MapEnd => {
                if let Some(count) = self.count_
                    && count != self.entries_.len()
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.output_ = Some(core::mem::take(&mut self.entries_));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `Map<u64, u64>` 编码 generator：leaf value 用 `WriteEntry` 一次写出。
struct MapU64U64Gen<'v> {
    entries_: &'v [(u64, u64)],
    index_: usize,
    state_: MapGenState,
}

/// leaf entry map 的 generator 阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MapGenState {
    Begin,
    Entry,
    End,
    Done,
}

impl<'v> MapU64U64Gen<'v> {
    fn new_(entries: &'v [(u64, u64)]) -> Self {
        MapU64U64Gen {
            entries_: entries,
            index_: 0usize,
            state_: MapGenState::Begin,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for MapU64U64Gen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            MapGenState::Begin => EncodeAction::WriteMapBegin {
                count: self.entries_.len(),
            },
            MapGenState::Entry => {
                let (key, value) = self.entries_[self.index_];
                EncodeAction::WriteEntry {
                    key_kind: TokenKind::U64,
                    key: EncodeValue::U64(key),
                    value_kind: TokenKind::U64,
                    value: EncodeValue::U64(value),
                }
            }
            MapGenState::End => EncodeAction::WriteMapEnd,
            MapGenState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (MapGenState::Begin, EncodeAck::MapBegin) => {
                self.state_ = if self.entries_.is_empty() {
                    MapGenState::End
                } else {
                    MapGenState::Entry
                };
            }
            (MapGenState::Entry, EncodeAck::Entry) => {
                self.index_ += 1usize;
                if self.index_ >= self.entries_.len() {
                    self.state_ = MapGenState::End;
                }
            }
            (MapGenState::End, EncodeAck::MapEnd) => self.state_ = MapGenState::Done,
            _ => {}
        }
    }
}

/// `Map<String, u64>` 解码 parser：JSON/MP 的 key 都是字符串。
#[derive(Debug)]
struct MapStrU64Parser {
    count_: Option<usize>,
    key_: Option<AbsString<Global>>,
    entries_: Vec<(AbsString<Global>, u64)>,
    output_: Option<Vec<(AbsString<Global>, u64)>>,
}

impl MapStrU64Parser {
    fn new_() -> Self {
        MapStrU64Parser {
            count_: None,
            key_: None,
            entries_: Vec::new(),
            output_: None,
        }
    }
}

impl TrMessageDecoder for MapStrU64Parser {
    type Output = Vec<(AbsString<Global>, u64)>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::MapBegin { count } => {
                self.count_ = count;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::String),
                })
            }
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } => {
                self.key_ = Some(AbsString::from(text));
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            TokenEvent::Value {
                kind: TokenKind::U64,
                value: ValueRef::U64(value),
            } => {
                let key = self.key_.take().ok_or(TrMessageError::UnexpectedToken)?;
                self.entries_.push((key, value));
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::String),
                })
            }
            TokenEvent::MapEnd => {
                if let Some(count) = self.count_
                    && count != self.entries_.len()
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.output_ = Some(core::mem::take(&mut self.entries_));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `Map<String, u64>` 编码 generator。
struct MapStrU64Gen<'v> {
    entries_: &'v [(&'v str, u64)],
    index_: usize,
    state_: MapGenState,
}

impl<'v> MapStrU64Gen<'v> {
    fn new_(entries: &'v [(&'v str, u64)]) -> Self {
        MapStrU64Gen {
            entries_: entries,
            index_: 0usize,
            state_: MapGenState::Begin,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for MapStrU64Gen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            MapGenState::Begin => EncodeAction::WriteMapBegin {
                count: self.entries_.len(),
            },
            MapGenState::Entry => {
                let (key, value) = self.entries_[self.index_];
                EncodeAction::WriteEntry {
                    key_kind: TokenKind::String,
                    key: EncodeValue::String(key),
                    value_kind: TokenKind::U64,
                    value: EncodeValue::U64(value),
                }
            }
            MapGenState::End => EncodeAction::WriteMapEnd,
            MapGenState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (MapGenState::Begin, EncodeAck::MapBegin) => {
                self.state_ = if self.entries_.is_empty() {
                    MapGenState::End
                } else {
                    MapGenState::Entry
                };
            }
            (MapGenState::Entry, EncodeAck::Entry) => {
                self.index_ += 1usize;
                if self.index_ >= self.entries_.len() {
                    self.state_ = MapGenState::End;
                }
            }
            (MapGenState::End, EncodeAck::MapEnd) => self.state_ = MapGenState::Done,
            _ => {}
        }
    }
}

/// `Map<u64, Vec<u64>>` 解码 parser：value 走容器（`WriteEntryBegin` +
/// `WriteSeqBegin` + ... + `WriteSeqEnd` + `WriteEntryEnd` 的镜像）。
#[derive(Debug)]
struct MapU64VecParser {
    phase_: MapU64VecPhase,
    count_: Option<usize>,
    map_count_: Option<usize>,
    key_: Option<u64>,
    bucket_: Vec<u64>,
    entries_: Vec<(u64, Vec<u64>)>,
    output_: Option<Vec<(u64, Vec<u64>)>>,
}

/// `Map<u64, Vec<u64>>` 解码阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MapU64VecPhase {
    Start,
    Key,
    SeqBegin,
    Elem,
    Done,
}

impl MapU64VecParser {
    fn new_() -> Self {
        MapU64VecParser {
            phase_: MapU64VecPhase::Start,
            count_: None,
            map_count_: None,
            key_: None,
            bucket_: Vec::new(),
            entries_: Vec::new(),
            output_: None,
        }
    }
}

impl TrMessageDecoder for MapU64VecParser {
    type Output = Vec<(u64, Vec<u64>)>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.phase_, event) {
            (MapU64VecPhase::Start, TokenEvent::MapBegin { count }) => {
                self.map_count_ = count;
                self.phase_ = MapU64VecPhase::Key;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            (
                MapU64VecPhase::Key,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(key),
                },
            ) => {
                self.key_ = Some(key);
                self.phase_ = MapU64VecPhase::SeqBegin;
                Ok(DecodeAction::NeedSeqBegin)
            }
            (MapU64VecPhase::SeqBegin, TokenEvent::SeqBegin { count }) => {
                self.count_ = count;
                self.bucket_ = Vec::new();
                self.phase_ = MapU64VecPhase::Elem;
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U64),
                    allow_null: false,
                })
            }
            (
                MapU64VecPhase::Elem,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.bucket_.push(value);
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U64),
                    allow_null: false,
                })
            }
            (MapU64VecPhase::Elem, TokenEvent::SeqEnd) => {
                if let Some(count) = self.count_
                    && count != self.bucket_.len()
                {
                    return Err(TrMessageError::CountMismatch);
                }
                let key = self.key_.take().ok_or(TrMessageError::UnexpectedToken)?;
                let bucket = core::mem::take(&mut self.bucket_);
                self.entries_.push((key, bucket));
                self.phase_ = MapU64VecPhase::Key;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            (MapU64VecPhase::Key, TokenEvent::MapEnd) => {
                if let Some(count) = self.map_count_
                    && count != self.entries_.len()
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.output_ = Some(core::mem::take(&mut self.entries_));
                self.phase_ = MapU64VecPhase::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `Map<u64, Vec<u64>>` 编码 generator（容器 value 走 Begin/End 组合）。
struct MapU64VecGen<'v> {
    entries_: &'v [(u64, Vec<u64>)],
    outer_: usize,
    inner_: usize,
    state_: MapVecGenState,
}

/// `Map<u64, Vec<u64>>` generator 阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MapVecGenState {
    Begin,
    EntryBegin,
    SeqBegin,
    Value,
    SeqEnd,
    EntryEnd,
    End,
    Done,
}

impl<'v> MapU64VecGen<'v> {
    fn new_(entries: &'v [(u64, Vec<u64>)]) -> Self {
        MapU64VecGen {
            entries_: entries,
            outer_: 0usize,
            inner_: 0usize,
            state_: MapVecGenState::Begin,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for MapU64VecGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            MapVecGenState::Begin => EncodeAction::WriteMapBegin {
                count: self.entries_.len(),
            },
            MapVecGenState::EntryBegin => EncodeAction::WriteEntryBegin {
                kind: TokenKind::U64,
                value: EncodeValue::U64(self.entries_[self.outer_].0),
            },
            MapVecGenState::SeqBegin => EncodeAction::WriteSeqBegin {
                count: self.entries_[self.outer_].1.len(),
            },
            MapVecGenState::Value => EncodeAction::WriteValue {
                kind: TokenKind::U64,
                value: EncodeValue::U64(self.entries_[self.outer_].1[self.inner_]),
            },
            MapVecGenState::SeqEnd => EncodeAction::WriteSeqEnd,
            MapVecGenState::EntryEnd => EncodeAction::WriteEntryEnd,
            MapVecGenState::End => EncodeAction::WriteMapEnd,
            MapVecGenState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (MapVecGenState::Begin, EncodeAck::MapBegin) => {
                self.state_ = if self.entries_.is_empty() {
                    MapVecGenState::End
                } else {
                    MapVecGenState::EntryBegin
                };
            }
            (MapVecGenState::EntryBegin, EncodeAck::EntryBegin) => {
                self.state_ = MapVecGenState::SeqBegin;
            }
            (MapVecGenState::SeqBegin, EncodeAck::SeqBegin) => {
                self.inner_ = 0usize;
                self.state_ = if self.entries_[self.outer_].1.is_empty() {
                    MapVecGenState::SeqEnd
                } else {
                    MapVecGenState::Value
                };
            }
            (MapVecGenState::Value, EncodeAck::Value) => {
                self.inner_ += 1usize;
                if self.inner_ >= self.entries_[self.outer_].1.len() {
                    self.state_ = MapVecGenState::SeqEnd;
                }
            }
            (MapVecGenState::SeqEnd, EncodeAck::SeqEnd) => {
                self.state_ = MapVecGenState::EntryEnd;
            }
            (MapVecGenState::EntryEnd, EncodeAck::EntryEnd) => {
                self.outer_ += 1usize;
                if self.outer_ >= self.entries_.len() {
                    self.state_ = MapVecGenState::End;
                } else {
                    self.state_ = MapVecGenState::EntryBegin;
                }
            }
            (MapVecGenState::End, EncodeAck::MapEnd) => self.state_ = MapVecGenState::Done,
            _ => {}
        }
    }
}

/// 嵌套 map 的 entry 列表（`u64 -> Vec<(u64, u64)>`），别名避免复杂类型。
type NestedEntries = Vec<(u64, Vec<(u64, u64)>)>;

/// `Map<u64, Map<u64, u64>>` 解码 parser：value 是嵌套 map（`NeedMapBegin`
/// 出现在 entry value 位置）。
#[derive(Debug)]
struct NestedMapParser {
    phase_: NestedMapPhase,
    outer_key_: Option<u64>,
    inner_key_: Option<u64>,
    inner_count_: Option<usize>,
    inner_: Vec<(u64, u64)>,
    entries_: NestedEntries,
    output_: Option<NestedEntries>,
}

/// 嵌套 map 解码阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NestedMapPhase {
    Start,
    OuterKey,
    InnerBegin,
    InnerEntries,
    InnerValue,
    Done,
}

impl NestedMapParser {
    fn new_() -> Self {
        NestedMapParser {
            phase_: NestedMapPhase::Start,
            outer_key_: None,
            inner_key_: None,
            inner_count_: None,
            inner_: Vec::new(),
            entries_: Vec::new(),
            output_: None,
        }
    }
}

impl TrMessageDecoder for NestedMapParser {
    type Output = NestedEntries;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.phase_, event) {
            (NestedMapPhase::Start, TokenEvent::MapBegin { .. }) => {
                self.phase_ = NestedMapPhase::OuterKey;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            (
                NestedMapPhase::OuterKey,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(key),
                },
            ) => {
                self.outer_key_ = Some(key);
                self.phase_ = NestedMapPhase::InnerBegin;
                Ok(DecodeAction::NeedMapBegin)
            }
            (NestedMapPhase::InnerBegin, TokenEvent::MapBegin { count }) => {
                self.inner_count_ = count;
                self.inner_ = Vec::new();
                self.phase_ = NestedMapPhase::InnerEntries;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            (
                NestedMapPhase::InnerEntries,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(key),
                },
            ) => {
                self.inner_key_ = Some(key);
                self.phase_ = NestedMapPhase::InnerValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (
                NestedMapPhase::InnerValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                let key = self
                    .inner_key_
                    .take()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                self.inner_.push((key, value));
                self.phase_ = NestedMapPhase::InnerEntries;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            (NestedMapPhase::InnerEntries, TokenEvent::MapEnd) => {
                if let Some(count) = self.inner_count_
                    && count != self.inner_.len()
                {
                    return Err(TrMessageError::CountMismatch);
                }
                let key = self
                    .outer_key_
                    .take()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let inner = core::mem::take(&mut self.inner_);
                self.entries_.push((key, inner));
                self.phase_ = NestedMapPhase::OuterKey;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            (NestedMapPhase::OuterKey, TokenEvent::MapEnd) => {
                self.output_ = Some(core::mem::take(&mut self.entries_));
                self.phase_ = NestedMapPhase::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `Map<u64, Map<u64, u64>>` 编码 generator（嵌套 map value）。
struct NestedMapGen<'v> {
    entries_: &'v [(u64, Vec<(u64, u64)>)],
    outer_: usize,
    inner_: usize,
    state_: NestedGenState,
}

/// 嵌套 map generator 阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NestedGenState {
    Begin,
    EntryBegin,
    InnerBegin,
    InnerEntry,
    InnerEnd,
    EntryEnd,
    End,
    Done,
}

impl<'v> NestedMapGen<'v> {
    fn new_(entries: &'v [(u64, Vec<(u64, u64)>)]) -> Self {
        NestedMapGen {
            entries_: entries,
            outer_: 0usize,
            inner_: 0usize,
            state_: NestedGenState::Begin,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for NestedMapGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            NestedGenState::Begin => EncodeAction::WriteMapBegin {
                count: self.entries_.len(),
            },
            NestedGenState::EntryBegin => EncodeAction::WriteEntryBegin {
                kind: TokenKind::U64,
                value: EncodeValue::U64(self.entries_[self.outer_].0),
            },
            NestedGenState::InnerBegin => EncodeAction::WriteMapBegin {
                count: self.entries_[self.outer_].1.len(),
            },
            NestedGenState::InnerEntry => {
                let (key, value) = self.entries_[self.outer_].1[self.inner_];
                EncodeAction::WriteEntry {
                    key_kind: TokenKind::U64,
                    key: EncodeValue::U64(key),
                    value_kind: TokenKind::U64,
                    value: EncodeValue::U64(value),
                }
            }
            NestedGenState::InnerEnd => EncodeAction::WriteMapEnd,
            NestedGenState::EntryEnd => EncodeAction::WriteEntryEnd,
            NestedGenState::End => EncodeAction::WriteMapEnd,
            NestedGenState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (NestedGenState::Begin, EncodeAck::MapBegin) => {
                self.state_ = if self.entries_.is_empty() {
                    NestedGenState::End
                } else {
                    NestedGenState::EntryBegin
                };
            }
            (NestedGenState::EntryBegin, EncodeAck::EntryBegin) => {
                self.state_ = NestedGenState::InnerBegin;
            }
            (NestedGenState::InnerBegin, EncodeAck::MapBegin) => {
                self.inner_ = 0usize;
                self.state_ = if self.entries_[self.outer_].1.is_empty() {
                    NestedGenState::InnerEnd
                } else {
                    NestedGenState::InnerEntry
                };
            }
            (NestedGenState::InnerEntry, EncodeAck::Entry) => {
                self.inner_ += 1usize;
                if self.inner_ >= self.entries_[self.outer_].1.len() {
                    self.state_ = NestedGenState::InnerEnd;
                }
            }
            (NestedGenState::InnerEnd, EncodeAck::MapEnd) => {
                self.state_ = NestedGenState::EntryEnd;
            }
            (NestedGenState::EntryEnd, EncodeAck::EntryEnd) => {
                self.outer_ += 1usize;
                if self.outer_ >= self.entries_.len() {
                    self.state_ = NestedGenState::End;
                } else {
                    self.state_ = NestedGenState::EntryBegin;
                }
            }
            (NestedGenState::End, EncodeAck::MapEnd) => self.state_ = NestedGenState::Done,
            _ => {}
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 自由 map：NeedMapBegin / NeedEntryOrEnd / MapBegin / MapEnd / WriteMap* / WriteEntry*
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 任意 `ValueRef` 整数变体 → `i128`（测试断言用；非整数返回 `None`）。
fn integer_value_(value: ValueRef<'_>) -> Option<i128> {
    match value {
        ValueRef::U8(value) => Some(i128::from(value)),
        ValueRef::U16(value) => Some(i128::from(value)),
        ValueRef::U32(value) => Some(i128::from(value)),
        ValueRef::U64(value) => Some(i128::from(value)),
        ValueRef::U128(value) => i128::try_from(value).ok(),
        ValueRef::I8(value) => Some(i128::from(value)),
        ValueRef::I16(value) => Some(i128::from(value)),
        ValueRef::I32(value) => Some(i128::from(value)),
        ValueRef::I64(value) => Some(i128::from(value)),
        ValueRef::I128(value) => Some(value),
        _ => None,
    }
}

/// 指定 key kind 的 `Map<K, u64>` 解码 parser（key 统一折成 `i128` 便于断言）。
#[derive(Debug)]
struct IntegerKeyParser {
    kind_: TokenKind,
    count_: Option<usize>,
    key_: Option<i128>,
    entries_: Vec<(i128, u64)>,
    output_: Option<Vec<(i128, u64)>>,
}

impl IntegerKeyParser {
    fn new_(kind: TokenKind) -> Self {
        IntegerKeyParser {
            kind_: kind,
            count_: None,
            key_: None,
            entries_: Vec::new(),
            output_: None,
        }
    }
}

impl TrMessageDecoder for IntegerKeyParser {
    type Output = Vec<(i128, u64)>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::MapBegin { count } => {
                self.count_ = count;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(self.kind_),
                })
            }
            TokenEvent::Value { kind, value } if kind == self.kind_ => {
                let parsed = integer_value_(value).ok_or(TrMessageError::WrongType)?;
                self.key_ = Some(parsed);
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            TokenEvent::Value {
                kind: TokenKind::U64,
                value: ValueRef::U64(value),
            } => {
                let key = self.key_.take().ok_or(TrMessageError::UnexpectedToken)?;
                self.entries_.push((key, value));
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(self.kind_),
                })
            }
            TokenEvent::MapEnd => {
                if let Some(count) = self.count_
                    && count != self.entries_.len()
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.output_ = Some(core::mem::take(&mut self.entries_));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// 只写一个 entry 的 generator（key kind / key / value 由测试指定）。
struct SingleEntryGen<'v> {
    key_kind_: TokenKind,
    key_: EncodeValue<'v>,
    value_: EncodeValue<'v>,
    state_: SingleEntryState,
}

/// 单 entry generator 阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SingleEntryState {
    Begin,
    Entry,
    End,
    Done,
}

impl<'v> SingleEntryGen<'v> {
    fn new_(key_kind: TokenKind, key: EncodeValue<'v>, value: EncodeValue<'v>) -> Self {
        SingleEntryGen {
            key_kind_: key_kind,
            key_: key,
            value_: value,
            state_: SingleEntryState::Begin,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for SingleEntryGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            SingleEntryState::Begin => EncodeAction::WriteMapBegin { count: 1usize },
            SingleEntryState::Entry => EncodeAction::WriteEntry {
                key_kind: self.key_kind_,
                key: self.key_.clone(),
                value_kind: TokenKind::U64,
                value: self.value_.clone(),
            },
            SingleEntryState::End => EncodeAction::WriteMapEnd,
            SingleEntryState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (SingleEntryState::Begin, EncodeAck::MapBegin) => {
                self.state_ = SingleEntryState::Entry;
            }
            (SingleEntryState::Entry, EncodeAck::Entry) => {
                self.state_ = SingleEntryState::End;
            }
            (SingleEntryState::End, EncodeAck::MapEnd) => {
                self.state_ = SingleEntryState::Done;
            }
            _ => {}
        }
    }
}

/// 只请求一个「不支持的 key kind」的 parser（错误路径测试用）。
struct UnsupportedKeyParser;

impl TrMessageDecoder for UnsupportedKeyParser {
    type Output = ();

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::MapBegin { .. } => Ok(DecodeAction::NeedEntryOrEnd {
                key: ::abs_denco::message::ElemKind::Value(TokenKind::Bool),
            }),
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<(), Self> {
        Ok(())
    }
}

/// 验证 `Map<u64, u64>` 的 1 字节窗口往返与精确 JSON 文本。
/// Verify one-byte-window round-trip and exact JSON text for `Map<u64, u64>`.
///
/// - 目标 / Goal：leaf entry 用 `WriteEntry` 一次写出 `"key":value`；整数 key
///   以十进制文本写进 JSON 字符串；解码按 `NeedMapBegin` → `NeedEntryOrEnd`
///   推进并把字符串 key 解析回 `u64`。
///   / Leaf entries are written by `WriteEntry` as `"key":value`; integer keys
///   become decimal text inside JSON strings; decoding advances through
///   `NeedMapBegin` → `NeedEntryOrEnd` and parses the string keys back to `u64`.
/// - 手段 / Method：两个 entry（含多字节 key/value）同步编码并与手写 JSON
///   比较，再用 1 字节输入窗口解码。
///   / Encode two entries (multi-digit key/value), compare with hand-written
///   JSON, then decode through a one-byte input window.
/// - 判定 / Criteria：文本等于 `{"1":2,"300":400}`；解码结果与输入相等。
///   / The text equals `{"1":2,"300":400}` and decoding yields the input.
#[test]
fn map_u64_u64_roundtrip_and_wire_() {
    let entries: Vec<(u64, u64)> = vec![(1u64, 2u64), (300u64, 400u64)];
    let config = compact_config_();
    let mut generator = MapU64U64Gen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("map 编码不应失败");
    assert_eq!(bytes, br#"{"1":2,"300":400}"#.to_vec());
    let decoded: Vec<(u64, u64)> =
        decode_sync_generic_(MapU64U64Parser::new_(), &bytes, &config).expect("map 解码不应失败");
    assert_eq!(decoded, entries);
}

/// 验证 `Map<String, u64>` 的往返与 key 转义。
/// Verify `Map<String, u64>` round-trip and key escaping.
///
/// - 目标 / Goal：String key 以 JSON 字符串（含转义）写出，解码按
///   `NeedEntryOrEnd{key: String}` 借用并拷贝 key。
///   / String keys are written as JSON strings (with escaping) and decoded via
///   `NeedEntryOrEnd{key: String}`.
/// - 手段 / Method：两个 entry（第二个 key 含 `"`）同步编码、手写 JSON 比较、
///   1 字节窗口解码。
///   / Encode two entries (the second key contains `"`), compare with
///   hand-written JSON and decode through a one-byte window.
/// - 判定 / Criteria：文本等于 `{"a":1,"b\"c":2}`；解码结果与输入相等。
///   / The text equals `{"a":1,"b\"c":2}` and decoding yields the input.
#[test]
fn map_str_u64_roundtrip_and_wire_() {
    let entries: Vec<(&str, u64)> = vec![("a", 1u64), ("b\"c", 2u64)];
    let config = compact_config_();
    let mut generator = MapStrU64Gen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("map 编码不应失败");
    assert_eq!(bytes, br#"{"a":1,"b\"c":2}"#.to_vec());
    let decoded: Vec<(AbsString<Global>, u64)> =
        decode_sync_generic_(MapStrU64Parser::new_(), &bytes, &config).expect("map 解码不应失败");
    let expected: Vec<(AbsString<Global>, u64)> = vec![
        (AbsString::from("a"), 1u64),
        (AbsString::from("b\"c"), 2u64),
    ];
    assert_eq!(decoded, expected);
}

/// `Map<String, String>` 解码 parser：用于验证「key/value 都带 `\uXXXX` 转义」
/// 的 JSON 对象（System.Text.Json 默认输出风格）。
/// `Map<String, String>` decode parser: validates JSON objects whose keys and
/// values both carry `\uXXXX` escapes (System.Text.Json default style).
#[derive(Debug)]
struct MapStrStrParser {
    count_: Option<usize>,
    key_: Option<AbsString<Global>>,
    entries_: Vec<(AbsString<Global>, AbsString<Global>)>,
    output_: Option<Vec<(AbsString<Global>, AbsString<Global>)>>,
}

impl MapStrStrParser {
    fn new_() -> Self {
        MapStrStrParser {
            count_: None,
            key_: None,
            entries_: Vec::new(),
            output_: None,
        }
    }
}

impl TrMessageDecoder for MapStrStrParser {
    type Output = Vec<(AbsString<Global>, AbsString<Global>)>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::MapBegin { count } => {
                self.count_ = count;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::String),
                })
            }
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } => match self.key_.take() {
                None => {
                    self.key_ = Some(AbsString::from(text));
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::String,
                    })
                }
                Some(key) => {
                    self.entries_.push((key, AbsString::from(text)));
                    Ok(DecodeAction::NeedEntryOrEnd {
                        key: ::abs_denco::message::ElemKind::Value(TokenKind::String),
                    })
                }
            },
            TokenEvent::MapEnd => {
                if let Some(count) = self.count_
                    && count != self.entries_.len()
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.output_ = Some(core::mem::take(&mut self.entries_));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// 验证 System.Text.Json 默认输出风格（中文/控制字符全部 `\uXXXX`）的 JSON
/// 对象可被 denco 解码。
/// Verify a System.Text.Json-style JSON object (non-ASCII and control characters
/// all written as `\uXXXX`) decodes with denco.
///
/// - 目标 / Goal：STJ 默认把中文和 `< 0x20` 控制字符转义成 `\uXXXX`（emoji 还会
///   用代理对）；这类 wire 必须可解，且 key/value 都正确反转义。
///   / STJ by default escapes CJK and `< 0x20` control characters as `\uXXXX`
///   (emoji additionally uses surrogate pairs); such wire must decode with keys
///   and values correctly unescaped.
/// - 手段 / Method：手工构造 `{"\u4e2d\u6587":"\u4e2d\u6587","ctrl":"\u0001"}`
///   与含 emoji 的等价 wire，用 1 字节 sync 窗口解码为 `Map<String, String>`。
///   / Hand-build `{"\u4e2d\u6587":"\u4e2d\u6587","ctrl":"\u0001"}` plus an
///   emoji-equivalent wire and decode into `Map<String, String>` through a
///   1-byte sync window.
/// - 判定 / Criteria：key/value 分别为 `中文`、`中文`、`ctrl`、`U+0001`、
///   `emoji`、`😀`，无错误。
///   / Keys/values are `中文`, `中文`, `ctrl`, U+0001, `emoji`, `😀` with no error.
#[test]
fn system_text_json_style_escapes_() {
    let config = compact_config_();
    let wire = br#"{"\u4e2d\u6587":"\u4e2d\u6587","ctrl":"\u0001","emoji":"\ud83d\ude00"}"#;
    let decoded = decode_sync_generic_(MapStrStrParser::new_(), wire, &config)
        .expect("STJ 默认风格转义应可解");
    let expected = vec![
        (AbsString::from("中文"), AbsString::from("中文")),
        (AbsString::from("ctrl"), AbsString::from("\u{1}")),
        (AbsString::from("emoji"), AbsString::from("😀")),
    ];
    assert_eq!(decoded, expected);
    let async_decoded = decode_async_generic_output_(MapStrStrParser::new_(), wire, &config)
        .expect("STJ 默认风格转义在异步驱动下也应可解");
    assert_eq!(async_decoded, expected);
}

/// 验证 `Map<u64, Vec<u64>>`（容器 value）的往返与 JSON 文本。
/// Verify `Map<u64, Vec<u64>>` round-trip and JSON text (container values).
///
/// - 目标 / Goal：容器 value 用 `WriteEntryBegin` + `WriteSeqBegin` +
///   `WriteValue` + `WriteSeqEnd` + `WriteEntryEnd` 写出，逗号/冒号由产品机
///   状态处理；解码在 key 事件后走 `NeedSeqBegin`。
///   / Container values use `WriteEntryBegin` + `WriteSeqBegin` + `WriteValue` +
///   `WriteSeqEnd` + `WriteEntryEnd`; commas/colons are handled by the product
///   machine state and decoding goes through `NeedSeqBegin` after the key.
/// - 手段 / Method：一个 2 元素 seq 与一个空 seq 的 entry 同步编码/解码。
///   / Encode and decode entries with a 2-element seq and an empty seq.
/// - 判定 / Criteria：文本等于 `{"1":[2,300],"4":[]}`；解码结果与输入相等。
///   / The text equals `{"1":[2,300],"4":[]}` and decoding yields the input.
#[test]
fn map_u64_vec_roundtrip_and_wire_() {
    let entries: Vec<(u64, Vec<u64>)> = vec![(1u64, vec![2u64, 300u64]), (4u64, Vec::new())];
    let config = compact_config_();
    let mut generator = MapU64VecGen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("map 编码不应失败");
    assert_eq!(bytes, br#"{"1":[2,300],"4":[]}"#.to_vec());
    let decoded: Vec<(u64, Vec<u64>)> =
        decode_sync_generic_(MapU64VecParser::new_(), &bytes, &config).expect("map 解码不应失败");
    assert_eq!(decoded, entries);
}

/// 验证嵌套 map value 的往返与 JSON 文本。
/// Verify nested-map values round-trip and JSON text.
///
/// - 目标 / Goal：entry value 是另一个自由 map 时 `NeedMapBegin` 在 entry
///   value 位置工作，内层 `}` 后回到外层 `NeedEntryOrEnd`。
///   / When an entry value is another free map, `NeedMapBegin` works at the
///   entry-value position and returns to the outer `NeedEntryOrEnd` after the
///   inner `}`.
/// - 手段 / Method：一个含 1 个内层 entry 的 value 与一个空内层 map 的 value
///   同步编码/解码。
///   / Encode and decode a value with one inner entry and a value with an empty
///   inner map.
/// - 判定 / Criteria：文本等于 `{"1":{"2":3},"4":{}}`；解码结果与输入相等。
///   / The text equals `{"1":{"2":3},"4":{}}` and decoding yields the input.
#[test]
fn map_nested_value_roundtrip_and_wire_() {
    let entries: Vec<(u64, Vec<(u64, u64)>)> = vec![(1u64, vec![(2u64, 3u64)]), (4u64, Vec::new())];
    let config = compact_config_();
    let mut generator = NestedMapGen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("map 编码不应失败");
    assert_eq!(bytes, br#"{"1":{"2":3},"4":{}}"#.to_vec());
    let decoded: Vec<(u64, Vec<(u64, u64)>)> =
        decode_sync_generic_(NestedMapParser::new_(), &bytes, &config).expect("map 解码不应失败");
    assert_eq!(decoded, entries);
}

/// 验证空 map 的编码与解码。
/// Verify encoding and decoding of an empty map.
///
/// - 目标 / Goal：空 map 编码为 `{}`；解码 `MapBegin{count:None}` 后 peek `}` 即
///   发 `MapEnd`，不读任何 key。
///   / An empty map encodes as `{}`; after `MapBegin{count:None}` the decoder
///   peeks `}` and emits `MapEnd` without reading any key.
/// - 手段 / Method：用空 entry 列表编码/解码。
///   / Encode and decode with an empty entry list.
/// - 判定 / Criteria：文本为 `{}`；解码结果为空 `Vec`。
///   / The text is `{}` and the decoded output is an empty `Vec`.
#[test]
fn map_empty_roundtrip_() {
    let entries: Vec<(u64, u64)> = Vec::new();
    let config = compact_config_();
    let mut generator = MapU64U64Gen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("空 map 编码不应失败");
    assert_eq!(bytes, b"{}".to_vec());
    let decoded: Vec<(u64, u64)> = decode_sync_generic_(MapU64U64Parser::new_(), &bytes, &config)
        .expect("空 map 解码不应失败");
    assert!(decoded.is_empty());
}

/// 验证整数 key 的十进制格式化（含 `u128::MAX` / `i128::MIN`）。
/// Verify decimal formatting of integer keys (including `u128::MAX` / `i128::MIN`).
///
/// - 目标 / Goal：整数 key 按十进制写进 JSON 字符串；无符号不写正号、有符号
///   负数带 `-`，且 128 位极值也正确。
///   / Integer keys become decimal JSON strings; unsigned keys have no `+` sign,
///   signed negatives keep `-`, and 128-bit extremes are rendered correctly.
/// - 手段 / Method：用单 entry generator 分别写 U8=200、I32=-5、
///   U128=u128::MAX、I128=i128::MIN 的 map。
///   / Use a single-entry generator to write maps keyed by U8=200, I32=-5,
///   U128=u128::MAX and I128=i128::MIN.
/// - 判定 / Criteria：文本分别为 `{"200":7}`、`{"-5":7}`、
///   `{"340282366920938463463374607431768211455":7}`、
///   `{"-170141183460469231731687303715884105728":7}`。
///   / The texts are the four expected strings.
#[test]
fn map_integer_key_format_() {
    let config = compact_config_();
    let cases: Vec<(TokenKind, EncodeValue<'static>, &str)> = vec![
        (TokenKind::U8, EncodeValue::U8(200u8), r#"{"200":7}"#),
        (TokenKind::I32, EncodeValue::I32(-5i32), r#"{"-5":7}"#),
        (
            TokenKind::U128,
            EncodeValue::U128(u128::MAX),
            r#"{"340282366920938463463374607431768211455":7}"#,
        ),
        (
            TokenKind::I128,
            EncodeValue::I128(i128::MIN),
            r#"{"-170141183460469231731687303715884105728":7}"#,
        ),
    ];
    for (kind, key, expected) in cases {
        let mut generator = SingleEntryGen::new_(kind, key, EncodeValue::U64(7u64));
        let bytes = encode_sync_generic_(&mut generator, &config).expect("整数 key 编码不应失败");
        assert_eq!(bytes, expected.as_bytes().to_vec(), "kind = {kind:?}");
    }
}

/// 验证 JSON 整数 key 的十进制解析（含负数）。
/// Verify decimal parsing of JSON integer keys (including negatives).
///
/// - 目标 / Goal：对象 key 字符串按 K 类型解析成对应整数：`{"200":7}` 对
///   `u8` key 得到 200，`{"-5":7}` 对 `i32` key 得到 -5。
///   / Object key strings parse into the K integer type: `{"200":7}` gives 200
///   for a `u8` key and `{"-5":7}` gives -5 for an `i32` key.
/// - 手段 / Method：用按 kind 参数化的 parser 分别解码两段 JSON。
///   / Decode both JSON texts with a kind-parameterized parser.
/// - 判定 / Criteria：解码结果分别为 `[(200, 7)]` 与 `[(-5, 7)]`。
///   / The decoded outputs are `[(200, 7)]` and `[(-5, 7)]`.
#[test]
fn map_integer_key_decode_() {
    let config = compact_config_();
    let decoded: Vec<(i128, u64)> = decode_sync_generic_(
        IntegerKeyParser::new_(TokenKind::U8),
        br#"{"200":7}"#,
        &config,
    )
    .expect("u8 key 解码不应失败");
    assert_eq!(decoded, vec![(200i128, 7u64)]);
    let decoded: Vec<(i128, u64)> = decode_sync_generic_(
        IntegerKeyParser::new_(TokenKind::I32),
        br#"{"-5":7}"#,
        &config,
    )
    .expect("i32 key 解码不应失败");
    assert_eq!(decoded, vec![(-5i128, 7u64)]);
}

/// 验证整数 key 的范围 / 语法 / 溢出错误。
/// Verify range / syntax / overflow errors for integer keys.
///
/// - 目标 / Goal：key 文本装不进目标类型报 `OutOfRange`；非数字文本报
///   `InvalidSyntax`；文本超出 `u128` 载体报 `NumberOverflow`。
///   / A key text that does not fit the target type yields `OutOfRange`; a
///   non-digit text yields `InvalidSyntax`; a text beyond the `u128` carrier
///   yields `NumberOverflow`.
/// - 手段 / Method：分别用 u8 key 解码 `{"300":1}` / `{"abc":1}`，用 u128 key
///   解码 40 位数字 key。
///   / Decode `{"300":1}` / `{"abc":1}` with a u8 key and a 40-digit key with a
///   u128 key.
/// - 判定 / Criteria：错误种类依次为 `Token(OutOfRange)`、`Token(InvalidSyntax)`、
///   `Token(NumberOverflow)`，且错误定位在 key 字符串结束处（`sum()` 分别为
///   6、6、43）。
///   / The kinds are `Token(OutOfRange)`, `Token(InvalidSyntax)` and
///   `Token(NumberOverflow)`, positioned at the end of the key string (`sum()`
///   is 6, 6 and 43).
#[test]
fn map_key_range_and_syntax_errors_() {
    let config = compact_config_();
    let cases: Vec<(TokenKind, &[u8], JsonDecodeKind, usize)> = vec![
        (
            TokenKind::U8,
            br#"{"300":1}"#,
            JsonDecodeKind::OutOfRange,
            6usize,
        ),
        (
            TokenKind::U8,
            br#"{"abc":1}"#,
            JsonDecodeKind::InvalidSyntax,
            6usize,
        ),
        (
            TokenKind::U128,
            b"{\"1111111111111111111111111111111111111111\":1}",
            JsonDecodeKind::NumberOverflow,
            43usize,
        ),
    ];
    for (kind, bytes, expected_kind, expected_sum) in cases {
        match decode_sync_generic_(IntegerKeyParser::new_(kind), bytes, &config) {
            Err(DecodeFailure::Machine(error)) => {
                assert_eq!(
                    error.kind(),
                    JsonMessageDecodeKind::Token(expected_kind),
                    "kind = {kind:?}"
                );
                assert_eq!(error.sum(), expected_sum, "kind = {kind:?}");
            }
            other => panic!("应报 {expected_kind:?}，实际：{other:?}"),
        }
    }
}

/// 验证不支持 key kind 的解码错误。
/// Verify the decode error for an unsupported key kind.
///
/// - 目标 / Goal：parser 请求 bool key 时，token 层在对象首个 key 位置报
///   `UnsupportedMapKey`（尚未读字符串）。
///   / When the parser requests a bool key, the token layer reports
///   `UnsupportedMapKey` at the first key position (before reading the string).
/// - 手段 / Method：用只请求 bool key 的 parser 解码 `{"1":2}`。
///   / Decode `{"1":2}` with a parser that requests a bool key.
/// - 判定 / Criteria：错误种类为 `JsonMessageDecodeKind::UnsupportedMapKey`，
///   `sum() == 1`（错误定位在 `{` 之后）。
///   / The kind is `JsonMessageDecodeKind::UnsupportedMapKey` with `sum() == 1`
///   (positioned right after `{`).
#[test]
fn error_unsupported_map_key_decode_() {
    let config = compact_config_();
    match decode_sync_generic_(UnsupportedKeyParser, br#"{"1":2}"#, &config) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(error.kind(), JsonMessageDecodeKind::UnsupportedMapKey);
            assert_eq!(error.sum(), 1usize);
        }
        other => panic!("应报 UnsupportedMapKey，实际：{other:?}"),
    }
}

/// 验证不支持 key kind 的编码错误。
/// Verify the encode error for an unsupported key kind.
///
/// - 目标 / Goal：generator 用 `WriteEntry{key_kind: Bool, ...}` 写 bool key 时，
///   产品机在写出 key 之前报 `JsonEncodeKind::UnsupportedMapKey`。
///   / When a generator writes a bool key via `WriteEntry{key_kind: Bool, ...}`,
///   the product machine reports `JsonEncodeKind::UnsupportedMapKey` before
///   writing the key.
/// - 手段 / Method：用单 entry generator 写 bool key。
///   / Write a bool key with the single-entry generator.
/// - 判定 / Criteria：错误种类为 `JsonEncodeKind::UnsupportedMapKey`，且
///   `written() == 1`（`{` 已写出）。
///   / The kind is `JsonEncodeKind::UnsupportedMapKey` with `written() == 1`
///   (the `{` was already written).
#[test]
fn error_unsupported_map_key_encode_() {
    let config = compact_config_();
    let mut generator = SingleEntryGen::new_(
        TokenKind::Bool,
        EncodeValue::Bool(true),
        EncodeValue::U64(7u64),
    );
    match encode_sync_generic_(&mut generator, &config) {
        Err(error) => {
            assert_eq!(error.kind(), JsonEncodeKind::UnsupportedMapKey);
            assert_eq!(error.written(), 1usize);
        }
        Ok(bytes) => panic!("应报 UnsupportedMapKey，实际写出：{bytes:?}"),
    }
}

/// 验证自由 map 的语法错误（缺冒号 / 尾逗号）。
/// Verify free-map syntax errors (missing colon / trailing comma).
///
/// - 目标 / Goal：`{"1" 2}` 缺冒号、`{"1":2,}` 尾逗号都报 JSON 语法错误。
///   / `{"1" 2}` (missing colon) and `{"1":2,}` (trailing comma) both yield JSON
///   syntax errors.
/// - 手段 / Method：用 `Map<u64, u64>` parser 解码这两段文本。
///   / Decode both texts with the `Map<u64, u64>` parser.
/// - 判定 / Criteria：错误种类为 `Token(InvalidSyntax)`。
///   / The kind is `Token(InvalidSyntax)`.
#[test]
fn error_map_syntax_() {
    let config = compact_config_();
    let cases: [&[u8]; 2usize] = [br#"{"1" 2}"#, br#"{"1":2,}"#];
    for bytes in cases {
        match decode_sync_generic_(MapU64U64Parser::new_(), bytes, &config) {
            Err(DecodeFailure::Machine(error)) => {
                assert_eq!(
                    error.kind(),
                    JsonMessageDecodeKind::Token(JsonDecodeKind::InvalidSyntax)
                );
            }
            other => panic!("应报 InvalidSyntax，实际：{other:?}"),
        }
    }
}

/// 验证自由 map 的真实异步编解码与同步一致。
/// Verify real async free-map encode/decode matches the sync path.
///
/// - 目标 / Goal：同一产品机在 `abs_buff` 异步设备（1 字节 demand）下产出与
///   同步一致的 JSON 文本和输出。
///   / The same product machine produces identical JSON text and output on
///   `abs_buff` devices with a one-byte demand.
/// - 手段 / Method：先取同步编码字节，再用异步 generator 编码、异步 parser
///   解码。
///   / Take the sync bytes, then run async encode and async decode.
/// - 判定 / Criteria：异步编码文本 == 同步文本；异步解码输出 == 同步输出。
///   / Async encode text equals sync text and async decode output equals sync
///   output.
#[test]
fn async_map_matches_sync_() {
    let entries: Vec<(u64, u64)> = vec![(1u64, 2u64), (300u64, 400u64)];
    let config = compact_config_();
    let mut sync_generator = MapU64U64Gen::new_(&entries);
    let sync_bytes =
        encode_sync_generic_(&mut sync_generator, &config).expect("同步 map 编码不应失败");
    let mut async_generator = MapU64U64Gen::new_(&entries);
    let async_bytes =
        encode_async_generic_bytes_(&mut async_generator, &config).expect("异步 map 编码不应失败");
    assert_eq!(async_bytes, sync_bytes);
    let mut parser = MapU64U64Parser::new_();
    let mut reader = SliceBuffRead::new(&async_bytes);
    block_on_(decode_async_generic_(
        &mut parser,
        &config,
        &mut reader,
        NonCancellableToken::new(),
    ))
    .expect("异步 map 解码不应失败");
    let decoded = parser.finish().expect("异步 map 协议应完成");
    assert_eq!(decoded, entries);
}

// == 容器型 Option<map>（NeedMapBeginOrNull） ================================

/// `Option<Map<String, u64>>` 的解码结果（避免重复书写嵌套泛型）。
type OptStringMap = Option<Vec<(AbsString<Global>, u64)>>;

/// 把「自由 JSON 对象或显式 `null`」解码为 `Option<Map<String, u64>>` 的
/// 手写 parser。
///
/// `start()` 直接返回 `DecodeAction::NeedMapBeginOrNull`：`null` 走
/// `TokenEvent::Null`（`None`），对象头回退 `NeedMapBegin` 后按
/// `NeedEntryOrEnd` / `NeedValue` 交替推进（`Some`）。
#[derive(Debug)]
struct OptionMapParser {
    state_: OptionMapPhase,
    count_: Option<usize>,
    key_: Option<AbsString<Global>>,
    entries_: Vec<(AbsString<Global>, u64)>,
    output_: Option<OptStringMap>,
}

/// `OptionMapParser` 的阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptionMapPhase {
    Start,
    Entries,
    Done,
}

impl OptionMapParser {
    fn new_() -> Self {
        OptionMapParser {
            state_: OptionMapPhase::Start,
            count_: None,
            key_: None,
            entries_: Vec::new(),
            output_: None,
        }
    }
}

impl TrMessageDecoder for OptionMapParser {
    type Output = OptStringMap;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBeginOrNull
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (OptionMapPhase::Start, TokenEvent::Null) => {
                self.output_ = Some(None);
                self.state_ = OptionMapPhase::Done;
                Ok(DecodeAction::Done)
            }
            (OptionMapPhase::Start, TokenEvent::MapBegin { count }) => {
                self.count_ = count;
                self.state_ = OptionMapPhase::Entries;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::String),
                })
            }
            (
                OptionMapPhase::Entries,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
            ) => {
                self.key_ = Some(AbsString::from(text));
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (
                OptionMapPhase::Entries,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                let key = self.key_.take().ok_or(TrMessageError::UnexpectedToken)?;
                self.entries_.push((key, value));
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::String),
                })
            }
            (OptionMapPhase::Entries, TokenEvent::MapEnd) => {
                if let Some(count) = self.count_
                    && count != self.entries_.len()
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.output_ = Some(Some(core::mem::take(&mut self.entries_)));
                self.state_ = OptionMapPhase::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// 对单组「期望值 + JSON 文本」做 1 字节 sync 与真实 async 解码断言。
fn assert_option_map_case_(wire: &[u8], expected: OptStringMap, config: &JsonFormatConfig) {
    let decoded = decode_sync_generic_(OptionMapParser::new_(), wire, config)
        .expect("NeedMapBeginOrNull 同步解码不应失败");
    assert_eq!(decoded, expected);
    let async_decoded = decode_async_generic_output_(OptionMapParser::new_(), wire, config)
        .expect("NeedMapBeginOrNull 异步解码不应失败");
    assert_eq!(async_decoded, expected);
}

/// 验证 `NeedMapBeginOrNull` 的 `null` / 对象双路径（JSON 产品机）。
/// Verify both the `null` and object paths of `NeedMapBeginOrNull` (JSON
/// machine).
///
/// - 目标 / Goal：`start()` 返回 `NeedMapBeginOrNull` 时，`null` 由
///   `start_container_null_` 跨 feed 匹配并发出 `TokenEvent::Null`（解出
///   `None`）；对象头回退 `NeedMapBegin` 并发 `MapBegin`/entry/`MapEnd`
///   （解出 `Some`）。
///   / With `start()` returning `NeedMapBeginOrNull`, `null` is matched across
///   feeds by `start_container_null_` and emitted as `TokenEvent::Null`
///   (yielding `None`), while an object header falls back to `NeedMapBegin` and
///   emits `MapBegin`/entry/`MapEnd` (yielding `Some`).
/// - 手段 / Method：手写最小 parser `OptionMapParser`，用 1 字节 sync 窗口
///   （`null` 的 4 个字节必然跨 4 次 feed）与真实 async 驱动分别解码
///   `"null"`、`"{}"`、`{"a":1}`。
///   / Hand-written minimal `OptionMapParser`; `"null"`, `"{}"` and `{"a":1}`
///   are decoded through a one-byte sync window (the four bytes of `null`
///   necessarily cross four feeds) and through real async.
/// - 判定 / Criteria：三组分别解出 `None`、`Some(vec![])`、
///   `Some(vec![("a", 1)])`，且 sync 与 async 结果一致、`finish()` 成功。
///   / They decode to `None`, `Some(vec![])` and `Some(vec![("a", 1)])`
///   respectively; sync and async agree and `finish()` succeeds.
#[test]
fn option_map_begin_or_null_decode_() {
    let config = compact_config_();
    // `null`：4 个字节跨 4 次 feed 匹配，完成后发 `TokenEvent::Null`。
    assert_option_map_case_(b"null", None, &config);
    // 空对象：回退 `NeedMapBegin`，`MapBegin` 后立即合成 `MapEnd`。
    assert_option_map_case_(b"{}", Some(Vec::new()), &config);
    // 1 个 entry：JSON key `"a"` 保持字符串，value 为 1。
    assert_option_map_case_(
        br#"{"a":1}"#,
        Some(vec![(AbsString::from("a"), 1u64)]),
        &config,
    );
}

// == 序列元素位置的自由 map（ElemKind::Map） ==================================

/// `Vec<Option<Map<String, u64>>>` 的解码结果。
type OptStrMapSeq = Vec<Option<Vec<(AbsString<Global>, u64)>>>;

/// 元素位置可以是自由 JSON 对象（或显式 `null`）的序列 parser。
///
/// `allow_null_` 为 `false` 时元素动作是
/// `NeedElemOrEnd { elem: ElemKind::Map, allow_null: false }`（`Vec<map>`）；
/// 为 `true` 时是 `allow_null: true`（`Vec<Option<map>>`，`null` 解成 `None`）。
#[derive(Debug)]
struct MapSeqParser {
    state_: MapSeqPhase,
    allow_null_: bool,
    elements_: OptStrMapSeq,
    map_count_: Option<usize>,
    map_key_: Option<AbsString<Global>>,
    map_entries_: Vec<(AbsString<Global>, u64)>,
    output_: Option<OptStrMapSeq>,
}

/// `MapSeqParser` 的阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MapSeqPhase {
    Start,
    Elements,
    MapEntries,
    Done,
}

impl MapSeqParser {
    fn new_(allow_null: bool) -> Self {
        MapSeqParser {
            state_: MapSeqPhase::Start,
            allow_null_: allow_null,
            elements_: Vec::new(),
            map_count_: None,
            map_key_: None,
            map_entries_: Vec::new(),
            output_: None,
        }
    }

    /// 元素位置动作：`ElemKind::Map` + 构造时给定的 `allow_null`。
    fn elem_action_(&self) -> DecodeAction {
        DecodeAction::NeedElemOrEnd {
            elem: ElemKind::Map,
            allow_null: self.allow_null_,
        }
    }
}

impl TrMessageDecoder for MapSeqParser {
    type Output = OptStrMapSeq;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (MapSeqPhase::Start, TokenEvent::SeqBegin { .. }) => {
                self.state_ = MapSeqPhase::Elements;
                Ok(self.elem_action_())
            }
            (MapSeqPhase::Elements, TokenEvent::Null) => {
                self.elements_.push(None);
                Ok(self.elem_action_())
            }
            (MapSeqPhase::Elements, TokenEvent::MapBegin { count }) => {
                self.map_count_ = count;
                self.state_ = MapSeqPhase::MapEntries;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::String),
                })
            }
            (
                MapSeqPhase::MapEntries,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
            ) => {
                self.map_key_ = Some(AbsString::from(text));
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (
                MapSeqPhase::MapEntries,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                let key = self
                    .map_key_
                    .take()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                self.map_entries_.push((key, value));
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::String),
                })
            }
            (MapSeqPhase::MapEntries, TokenEvent::MapEnd) => {
                if let Some(count) = self.map_count_
                    && count != self.map_entries_.len()
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.elements_
                    .push(Some(core::mem::take(&mut self.map_entries_)));
                self.state_ = MapSeqPhase::Elements;
                Ok(self.elem_action_())
            }
            (MapSeqPhase::Elements, TokenEvent::SeqEnd) => {
                self.output_ = Some(core::mem::take(&mut self.elements_));
                self.state_ = MapSeqPhase::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// 对一组序列元素期望值做 1 字节 sync 与真实 async 解码断言。
fn assert_map_seq_case_(
    wire: &[u8],
    expected: OptStrMapSeq,
    allow_null: bool,
    config: &JsonFormatConfig,
) {
    let decoded = decode_sync_generic_(MapSeqParser::new_(allow_null), wire, config)
        .expect("ElemKind::Map 同步解码不应失败");
    assert_eq!(decoded, expected);
    let async_decoded = decode_async_generic_output_(MapSeqParser::new_(allow_null), wire, config)
        .expect("ElemKind::Map 异步解码不应失败");
    assert_eq!(async_decoded, expected);
}

/// 验证序列元素位置自由 map（`ElemKind::Map`）的解码（JSON 产品机）。
/// Verify free-map elements (`ElemKind::Map`) in a sequence (JSON machine).
///
/// - 目标 / Goal：Seq 元素返回 `NeedElemOrEnd { elem: ElemKind::Map,
///   allow_null: false }` 时，token 层在元素位置期望 `{`、push Map 帧并发
///   `MapBegin { count: None }`；entry 走 `NeedEntryOrEnd`（对象 key 为字符串），
///   `}` 合成 `MapEnd` 后外层 Seq 逗号状态机继续工作。
///   / With `NeedElemOrEnd { elem: ElemKind::Map, allow_null: false }` the token
///   layer expects `{` at the element position, pushes a Map frame and emits
///   `MapBegin { count: None }`; entries go through `NeedEntryOrEnd` (string
///   object keys), `}` synthesizes `MapEnd` and the outer sequence comma state
///   machine keeps working.
/// - 手段 / Method：手写 `MapSeqParser` + 1 字节窗口 sync 与真实 async 解码
///   `[{"a":1},{}]`（`{`、key、逗号与 `}` 全部跨 feed）与 `[]`。
///   / Hand-written `MapSeqParser` decodes `[{"a":1},{}]` (the `{`, key, commas
///   and `}` all cross feeds) and `[]` through a one-byte window and real async.
/// - 判定 / Criteria：分别解出 `[Some([("a",1)]), Some([])]` 与 `[]`，且 sync
///   与 async 一致、`finish()` 成功。
///   / They decode to `[Some([("a",1)]), Some([])]` and `[]` respectively; sync
///   and async agree and `finish()` succeeds.
#[test]
fn elem_map_in_seq_decode_() {
    let config = compact_config_();
    assert_map_seq_case_(
        br#"[{"a":1},{}]"#,
        vec![Some(vec![(AbsString::from("a"), 1u64)]), Some(Vec::new())],
        false,
        &config,
    );
    assert_map_seq_case_(b"[]", Vec::new(), false, &config);
}

/// 验证 `Vec<Option<map>>` 元素位置的显式 null（`ElemKind::Map` + allow_null）。
/// Verify the explicit null at a `Vec<Option<map>>` element position.
///
/// - 目标 / Goal：`NeedElemOrEnd { elem: ElemKind::Map, allow_null: true }` 下
///   元素位置的 `null` 由 `start_container_null_` 跨 feed 匹配并发出
///   `TokenEvent::Null`，parser 解出 `None`；后续对象元素仍解出 `Some`。
///   / Under `NeedElemOrEnd { elem: ElemKind::Map, allow_null: true }`, a `null`
///   at the element position is matched across feeds by
///   `start_container_null_` and emitted as `TokenEvent::Null` (yielding
///   `None`); a following object element still yields `Some`.
/// - 手段 / Method：手写 `MapSeqParser(allow_null = true)`，1 字节窗口 sync 与
///   真实 async 解码 `[null,{"a":1}]`。
///   / Hand-written `MapSeqParser(allow_null = true)` decodes
///   `[null,{"a":1}]` through a one-byte window and real async.
/// - 判定 / Criteria：解出 `[None, Some([("a",1)])]`，sync 与 async 一致。
///   / The output is `[None, Some([("a",1)])]` and sync agrees with async.
#[test]
fn elem_map_or_null_in_seq_decode_() {
    let config = compact_config_();
    assert_map_seq_case_(
        br#"[null,{"a":1}]"#,
        vec![None, Some(vec![(AbsString::from("a"), 1u64)])],
        true,
        &config,
    );
}
