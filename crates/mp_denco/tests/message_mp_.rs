//! MP 消息层产品机的真实字节集成测试（1 字节窗口 + 真实异步）。
//!
//! 手写 `MessageParser` / `MessageGen`（A 风格组合：父机以 `Option<KindParser>` /
//! `Option<KindGen<'v>>` 持有 enum 子机），覆盖：
//!
//! * `Message`（struct，TAG_WIDTH = u16）含 `id` / `title` / 字段级 `tags`
//!   （`NeedElemOrEnd`）/ `kind`（enum，TAG_WIDTH = u32）/ 可缺省 `opt`
//!   （`Option<u64>`，受 `OptionRepr` 控制）；
//! * 三种 struct 布局：`MapTag`（map + 固定宽度 tag）、`MapName`（map + MP str
//!   字段名）、`Array`（array + 位置 key，无 key 字节）；
//! * 1 字节输出窗口的同步编码 + 1 字节输入窗口的同步解码（`BufReader`）；
//! * 真实异步 `abs_buff` 驱动（1 字节 demand），字节与输出和同步完全一致；
//! * wire 逐字节断言与错误用例（未知字段/名字、未知 variant、宽度 marker、截断、
//!   Array 元素类型不符）。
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
use mp_denco::{
    MpDecodeKind, MpEncodeError, MpEncodeKind,
    message::{
        MpDecodeState, MpDecoder, MpEncodeState, MpEncoder, MpFormatConfig, MpMessageDecodeError,
        MpMessageDecodeKind, MpMessageDecoder, MpMessageEncoder, MpStructLayout,
    },
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// tag 常量（FNV-1a 截断 + salt 重哈希；测试内自包含）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

const fn fnv1a32_update_(hash: u32, bytes: &[u8]) -> u32 {
    let mut hash = hash;
    let mut index = 0usize;
    while index < bytes.len() {
        hash ^= bytes[index] as u32;
        hash = hash.wrapping_mul(0x0100_0193u32);
        index += 1usize;
    }
    hash
}

const fn fnv1a32_(bytes: &[u8]) -> u32 {
    fnv1a32_update_(0x811c_9dc5u32, bytes)
}

const fn resolve_tags_<const N: usize>(width: TagWidth, names: [&'static str; N]) -> [u32; N] {
    let mask = width.mask();
    let mut resolved = [0u32; N];
    let mut current = 0usize;
    while current < N {
        let base = fnv1a32_(names[current].as_bytes());
        let mut salt = 0u32;
        loop {
            let candidate = if salt == 0u32 {
                base & mask
            } else {
                let salt_bytes = salt.to_be_bytes();
                let hash = fnv1a32_update_(base, &[0x1fu8]);
                fnv1a32_update_(hash, &salt_bytes) & mask
            };
            let mut conflict = false;
            let mut index = 0usize;
            while index < current {
                if resolved[index] == candidate {
                    conflict = true;
                }
                index += 1usize;
            }
            if !conflict {
                resolved[current] = candidate;
                break;
            }
            salt += 1u32;
        }
        current += 1usize;
    }
    resolved
}

/// `Message` 的字段 key 宽度。
const MESSAGE_TAG_WIDTH: TagWidth = TagWidth::U16;
/// `Kind` 的 variant tag 宽度。
const KIND_TAG_WIDTH: TagWidth = TagWidth::U32;
/// `Message` 的声明字段个数（含可缺省 `opt`）。
const MESSAGE_FIELD_COUNT: usize = 5usize;
/// `Message` 的必需字段个数（不含 `opt`）。
const MESSAGE_REQUIRED_COUNT: usize = 4usize;
/// `Message` 的 `opt` 字段下标。
const MESSAGE_FIELD_OPT: usize = 4usize;
/// `Kind` union 的固定 arity。
const KIND_UNION_ARITY: usize = 2usize;

/// `Message` 字段名（声明顺序）。
const MESSAGE_FIELD_NAMES: [&str; MESSAGE_FIELD_COUNT] = ["id", "title", "tags", "kind", "opt"];
/// `Message` 字段 tag（u16 值域）。
const MESSAGE_TAGS: [u32; MESSAGE_FIELD_COUNT] =
    resolve_tags_(MESSAGE_TAG_WIDTH, MESSAGE_FIELD_NAMES);
/// `Kind` variant 名（声明顺序）。
const KIND_VARIANT_NAMES: [&str; KIND_UNION_ARITY] = ["Unit", "Num"];
/// `Kind` variant tag（u32 值域，与字段 tag 独立作用域）。
const KIND_TAGS: [u32; KIND_UNION_ARITY] = resolve_tags_(KIND_TAG_WIDTH, KIND_VARIANT_NAMES);
/// `Kind::Unit` 的 variant tag（常量模式匹配用）。
const KIND_UNIT_TAG: u32 = KIND_TAGS[0];
/// `Kind::Num` 的 variant tag（常量模式匹配用）。
const KIND_NUM_TAG: u32 = KIND_TAGS[1];

/// 构造 `Message` 第 `index` 个字段的编码侧身份。
fn message_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index,
        name: MESSAGE_FIELD_NAMES[index],
        tag: MESSAGE_TAGS[index],
    }
}

/// 构造 MP 固定宽度 tag 字节（u16 `0xcd`+2B / u32 `0xce`+4B）。
fn tag_bytes_(tag: u32, width: TagWidth) -> Vec<u8> {
    match width {
        TagWidth::U16 => {
            let bytes = (tag as u16).to_be_bytes();
            vec![0xcdu8, bytes[0], bytes[1]]
        }
        TagWidth::U32 => {
            let bytes = tag.to_be_bytes();
            vec![0xceu8, bytes[0], bytes[1], bytes[2], bytes[3]]
        }
    }
}

/// 构造 MP str 字节（测试只用到 fixstr，长度 ≤ 31）。
fn str_bytes_(value: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(value.len() + 1usize);
    bytes.push(0xa0u8 | value.len() as u8);
    bytes.extend_from_slice(value.as_bytes());
    bytes
}

/// 构造 MP u64 字节（测试只用到 0..=127 的 positive fixint）。
fn u64_bytes_(value: u64) -> Vec<u8> {
    vec![value as u8]
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用户类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 集成测试用户类型：struct 4 个必需字段 + 1 个可缺省 `Option<u64>` + enum 字段。
///
/// `opt_` 语义：`None` = 字段缺席；`Some(None)` = 显式 nil；`Some(Some(v))` = 有值。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Message {
    id_: u64,
    title_: AbsString<Global>,
    tags_: Vec<AbsString<Global>>,
    kind_: Kind,
    opt_: Option<Option<u64>>,
}

/// 集成测试 enum：unit / newtype 两个 variant。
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
    Tag,
    UnitValue,
    NumValue,
    UnionEnd,
    Done,
}

/// `Kind` 解码子机（TAG_WIDTH = u32）。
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

    const TAG_WIDTH: TagWidth = KIND_TAG_WIDTH;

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
                self.state_ = KindDecodeState::Tag;
                Ok(DecodeAction::NeedVariantTag {
                    tag_width: Self::TAG_WIDTH,
                })
            }
            (KindDecodeState::Tag, TokenEvent::VariantTag(KIND_UNIT_TAG)) => {
                self.state_ = KindDecodeState::UnitValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::Unit,
                })
            }
            (KindDecodeState::Tag, TokenEvent::VariantTag(KIND_NUM_TAG)) => {
                self.state_ = KindDecodeState::NumValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (KindDecodeState::Tag, TokenEvent::VariantTag(_)) => {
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

/// 按 key 的三种形态（Tag / Name / Index）匹配 `Message` 字段下标。
fn message_field_index_(key: FieldKey<'_>) -> Option<usize> {
    match key {
        FieldKey::Tag(tag) => MESSAGE_TAGS.iter().position(|candidate| *candidate == tag),
        FieldKey::Name(name) => MESSAGE_FIELD_NAMES
            .iter()
            .position(|candidate| *candidate == name),
        FieldKey::Index(index) => (index < MESSAGE_FIELD_COUNT).then_some(index),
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

/// `Message` 解码父机（TAG_WIDTH = u16），持有 `Option<KindParser>` 子机。
#[derive(Debug)]
struct MessageParser {
    state_: MessageDecodeState,
    /// 解码策略（来自 `MpFormatConfig.message`）。
    policies_: MessageConfig,
    /// `OrderPolicy::Fixed` 下上一个已知字段下标。
    last_index_: Option<usize>,
    seen_: [bool; MESSAGE_FIELD_COUNT],
    id_: Option<u64>,
    title_: Option<AbsString<Global>>,
    tags_: Vec<AbsString<Global>>,
    kind_parser_: Option<KindParser>,
    kind_value_: Option<Kind>,
    /// `opt` 字段：`None` = 缺席，`Some(None)` = 显式 nil，`Some(Some(v))` = 有值。
    opt_: Option<Option<u64>>,
    output_: Option<Message>,
}

impl MessageParser {
    fn new_(config: &MpFormatConfig) -> Self {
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

    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (MessageDecodeState::Start, TokenEvent::StructBegin { count }) => {
                // count 含未知/重复 entry，且 `opt` 可缺席；只要求不少于必需字段数。
                if let Some(count) = count
                    && count < MESSAGE_REQUIRED_COUNT
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = MessageDecodeState::Fields;
                self.last_index_ = None;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (MessageDecodeState::Fields, TokenEvent::FieldKey(key)) => {
                let Some(index) = message_field_index_(key) else {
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
                // 未知长度语义：parser 不记录 count/left，只表达「元素 or 结束」。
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
    Tag,
    UnitValue,
    NumValue,
    UnionEnd,
    Done,
}

/// `Kind` 编码子机（TAG_WIDTH = u32）。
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
    const TAG_WIDTH: TagWidth = KIND_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            KindEncodeState::Start => EncodeAction::WriteSeqBegin {
                count: KIND_UNION_ARITY,
            },
            KindEncodeState::Tag => {
                let index = match self.value_ {
                    Kind::Unit => 0usize,
                    Kind::Num(_) => 1usize,
                };
                EncodeAction::WriteVariantTag {
                    tag: KIND_TAGS[index],
                    width: KIND_TAG_WIDTH,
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
                self.state_ = KindEncodeState::Tag;
            }
            (KindEncodeState::Tag, EncodeAck::VariantTag) => {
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

/// `Message` 编码父机（TAG_WIDTH = u16），`tags` 是定长 seq、`kind` 委托子机。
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
    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v Message = self.value_;
        let key_width = Self::TAG_WIDTH;
        match self.state_ {
            MessageEncodeState::Start => EncodeAction::WriteStructBegin {
                // `opt` 缺席时少写一个字段（OptionRepr::Absent 的编码侧表现）。
                count: MESSAGE_REQUIRED_COUNT + usize::from(value.opt_.is_some()),
                key_width,
            },
            MessageEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: message_field_ref_(0usize),
                    key_width,
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(value.id_),
                },
                1usize => EncodeAction::WriteField {
                    field: message_field_ref_(1usize),
                    key_width,
                    kind: TokenKind::String,
                    value: EncodeValue::String(&value.title_),
                },
                2usize => EncodeAction::WriteFieldBegin {
                    field: message_field_ref_(2usize),
                    key_width,
                },
                3usize => EncodeAction::WriteFieldBegin {
                    field: message_field_ref_(3usize),
                    key_width,
                },
                4usize if value.opt_.is_some() => EncodeAction::WriteField {
                    field: message_field_ref_(4usize),
                    key_width,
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
    Machine(MpMessageDecodeError),
    /// 设备错误：测试只把它转成 `expect` 的 Debug 输出，字段本身不再单独读取。
    Io(#[allow(dead_code)] std::io::Error),
    Contract,
}

/// 1 字节输出窗口同步编码（通用 generator）。
fn encode_sync_generic_<'v, G: TrMessageEncoder<'v>>(
    generator: &mut G,
    config: &MpFormatConfig,
) -> Result<Vec<u8>, MpEncodeError> {
    let mut state = MpEncodeState::new();
    let mut machine = MpMessageEncoder::new(generator, &mut state, config);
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
    config: &MpFormatConfig,
) -> Result<Vec<u8>, MpEncodeError> {
    let mut generator = MessageGen::new_(message);
    encode_sync_generic_(&mut generator, config)
}

/// 1 字节输入窗口同步解码（通用 parser）。
///
/// EOF 视为 token 层截断：按驱动语义合成
/// `MpMessageDecodeKind::Token(UnexpectedEof)`，偏移为已消费字节数。
fn decode_sync_generic_<P: TrMessageDecoder>(
    mut parser: P,
    bytes: &[u8],
    config: &MpFormatConfig,
) -> Result<P::Output, DecodeFailure> {
    let mut state = MpDecodeState::new();
    let mut reader = BufReader::with_capacity(1usize, bytes);
    let mut consumed = 0usize;
    let outcome: Result<(), DecodeFailure> = {
        let mut machine = MpMessageDecoder::new(&mut parser, &mut state, config);
        loop {
            let window = reader.fill_buf().map_err(DecodeFailure::Io)?;
            if window.is_empty() {
                break Err(DecodeFailure::Machine(MpMessageDecodeError::new(
                    MpMessageDecodeKind::Token(MpDecodeKind::UnexpectedEof),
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
fn decode_sync_bytes_(bytes: &[u8], config: &MpFormatConfig) -> Result<Message, DecodeFailure> {
    decode_sync_generic_(MessageParser::new_(config), bytes, config)
}

/// 通用异步编码核心（1 字节 demand）。
async fn encode_async_generic_<'v, G, W, C>(
    generator: &mut G,
    config: &MpFormatConfig,
    writer: &mut W,
    cancel: C,
) -> Result<usize, String>
where
    G: TrMessageEncoder<'v>,
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
    <W as TrBuffTryWrite<u8>>::Err: fmt::Display,
{
    let mut state = MpEncodeState::new();
    let mut machine = MpMessageEncoder::new(generator, &mut state, config);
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
    config: &MpFormatConfig,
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
fn encode_async_bytes_(message: &Message, config: &MpFormatConfig) -> Result<Vec<u8>, String> {
    let mut generator = MessageGen::new_(message);
    encode_async_generic_bytes_(&mut generator, config)
}

/// 异步解码错误（结构化，便于断言类别与偏移）。
#[derive(Debug)]
enum AsyncDecodeFailure {
    Machine(MpMessageDecodeError),
    /// 设备/契约错误：测试只把它转成 Debug 输出，字段本身不再单独读取。
    Other(#[allow(dead_code)] String),
}

/// 通用异步解码核心（1 字节 demand）。
async fn decode_async_generic_<P: TrMessageDecoder, R, C>(
    parser: &mut P,
    config: &MpFormatConfig,
    reader: &mut R,
    cancel: C,
) -> Result<(), AsyncDecodeFailure>
where
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
    <R as TrBuffTryRead<u8>>::Err: fmt::Display,
{
    let mut state = MpDecodeState::new();
    let mut machine = MpMessageDecoder::new(parser, &mut state, config);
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

/// 真实异步解码（`Message`，1 字节 demand）。
fn decode_async_bytes_(bytes: &[u8], config: &MpFormatConfig) -> Result<Message, String> {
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

/// 结构化的异步解码错误（错误路径测试用；成功时返回 `Other` 说明意外成功）。
fn decode_async_error_<P: TrMessageDecoder>(
    mut parser: P,
    bytes: &[u8],
    config: &MpFormatConfig,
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

/// 16 元素 tags 样本：触发 array16 多字节头（`0xdc`+2B），覆盖头状态跨 feed。
fn sample_tags16_() -> Message {
    Message {
        id_: 5u64,
        title_: AbsString::from("t"),
        tags_: (0u32..16u32)
            .map(|index| AbsString::from(format!("t{index}").as_str()))
            .collect(),
        kind_: Kind::Num(0u64),
        opt_: None,
    }
}

/// `Kind::Unit` 样本：`Message { id: 1, title: "hi", tags: ["a","b"], Unit }`。
fn sample_unit_() -> Message {
    Message {
        id_: 1u64,
        title_: AbsString::from("hi"),
        tags_: vec![AbsString::from("a"), AbsString::from("b")],
        kind_: Kind::Unit,
        opt_: None,
    }
}

/// `Kind::Num` 样本：`Message { id: 7, title: "", tags: [], Num(42) }`。
fn sample_num_() -> Message {
    Message {
        id_: 7u64,
        title_: AbsString::from(""),
        tags_: Vec::new(),
        kind_: Kind::Num(42u64),
        opt_: None,
    }
}

/// `OptionRepr::Null` 样本：`opt = Some(None)`（wire 写 nil 0xc0）。
fn sample_opt_null_() -> Message {
    Message {
        id_: 3u64,
        title_: AbsString::from(""),
        tags_: Vec::new(),
        kind_: Kind::Num(0u64),
        opt_: Some(None),
    }
}

/// `Option<u64> = Some(Some(9))` 样本（验证 nil 之外的正常值路径）。
fn sample_opt_some_() -> Message {
    Message {
        id_: 3u64,
        title_: AbsString::from(""),
        tags_: Vec::new(),
        kind_: Kind::Num(0u64),
        opt_: Some(Some(9u64)),
    }
}

/// `Kind::Unit` 样本的期望 wire 字节。
fn wire_unit_() -> Vec<u8> {
    let mut bytes = vec![0x84u8];
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(1u64));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[1], MESSAGE_TAG_WIDTH));
    bytes.extend(str_bytes_("hi"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(str_bytes_("a"));
    bytes.extend(str_bytes_("b"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[3], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[0], KIND_TAG_WIDTH));
    bytes.push(0xc0u8);
    bytes
}

/// `Kind::Num` 样本的期望 wire 字节。
fn wire_num_() -> Vec<u8> {
    let mut bytes = vec![0x84u8];
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(7u64));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[1], MESSAGE_TAG_WIDTH));
    bytes.extend(str_bytes_(""));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.push(0x90u8);
    bytes.extend(tag_bytes_(MESSAGE_TAGS[3], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[1], KIND_TAG_WIDTH));
    bytes.extend(u64_bytes_(42u64));
    bytes
}

/// 16 元素 tags 样本的期望 wire 字节（含 array16 头）。
fn wire_tags16_() -> Vec<u8> {
    let mut bytes = vec![0x84u8];
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(5u64));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[1], MESSAGE_TAG_WIDTH));
    bytes.extend(str_bytes_("t"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.extend_from_slice(&[0xdcu8, 0x00u8, 0x10u8]);
    for index in 0u32..16u32 {
        bytes.extend(str_bytes_(format!("t{index}").as_str()));
    }
    bytes.extend(tag_bytes_(MESSAGE_TAGS[3], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[1], KIND_TAG_WIDTH));
    bytes.extend(u64_bytes_(0u64));
    bytes
}

/// `Kind::Unit` 样本在 MapName 布局下的期望 wire（字段名用 MP fixstr）。
fn wire_unit_map_name_() -> Vec<u8> {
    let mut bytes = vec![0x84u8];
    bytes.extend(str_bytes_("id"));
    bytes.extend(u64_bytes_(1u64));
    bytes.extend(str_bytes_("title"));
    bytes.extend(str_bytes_("hi"));
    bytes.extend(str_bytes_("tags"));
    bytes.push(0x92u8);
    bytes.extend(str_bytes_("a"));
    bytes.extend(str_bytes_("b"));
    bytes.extend(str_bytes_("kind"));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[0], KIND_TAG_WIDTH));
    bytes.push(0xc0u8);
    bytes
}

/// `Kind::Unit` 样本在 Array 布局下的期望 wire（array 头 + 按序值，无 key）。
fn wire_unit_array_() -> Vec<u8> {
    let mut bytes = vec![0x94u8];
    bytes.extend(u64_bytes_(1u64));
    bytes.extend(str_bytes_("hi"));
    bytes.push(0x92u8);
    bytes.extend(str_bytes_("a"));
    bytes.extend(str_bytes_("b"));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[0], KIND_TAG_WIDTH));
    bytes.push(0xc0u8);
    bytes
}

/// `opt = Some(None)` 样本在 MapTag + OptionRepr::Null 下的期望 wire。
fn wire_opt_null_() -> Vec<u8> {
    let mut bytes = vec![0x85u8];
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(3u64));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[1], MESSAGE_TAG_WIDTH));
    bytes.extend(str_bytes_(""));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.push(0x90u8);
    bytes.extend(tag_bytes_(MESSAGE_TAGS[3], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[1], KIND_TAG_WIDTH));
    bytes.extend(u64_bytes_(0u64));
    bytes.extend(tag_bytes_(
        MESSAGE_TAGS[MESSAGE_FIELD_OPT],
        MESSAGE_TAG_WIDTH,
    ));
    bytes.push(0xc0u8);
    bytes
}

/// `opt = Some(Some(9))` 样本在 MapTag + OptionRepr::Null 下的期望 wire。
fn wire_opt_some_() -> Vec<u8> {
    let mut bytes = wire_opt_null_();
    // 把末尾 nil 换成 positive fixint 9。
    let last = bytes.len() - 1usize;
    bytes[last] = 0x09u8;
    bytes
}

/// 构造「到 kind 字段 union 头」的字节前缀（用于未知 variant 错误用例）。
fn prefix_until_kind_union_() -> Vec<u8> {
    let mut bytes = vec![0x84u8];
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(1u64));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[1], MESSAGE_TAG_WIDTH));
    bytes.extend(str_bytes_(""));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.push(0x90u8);
    bytes.extend(tag_bytes_(MESSAGE_TAGS[3], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// MapTag 布局的默认配置（既有 MapTag 测试统一使用）。
fn map_tag_config_() -> MpFormatConfig {
    MpFormatConfig::map_tag_default()
}

/// 按布局与三种策略组装格式配置（`option_repr` 固定 Absent）。
fn policy_config_(
    layout: MpStructLayout,
    order: OrderPolicy,
    unknown: UnknownPolicy,
    duplicate: DuplicatePolicy,
) -> MpFormatConfig {
    MpFormatConfig::new(
        layout,
        MessageConfig {
            order,
            unknown,
            duplicate,
            option_repr: OptionRepr::Absent,
        },
    )
}

/// 选一个不在 `Message` schema 里的 u16 字段 tag（用于未知字段 wire）。
fn unknown_message_tag_() -> u32 {
    (0u32..=0xffffu32)
        .find(|tag| !MESSAGE_TAGS.contains(tag))
        .expect("u16 值域内一定存在未知字段 tag")
}

/// 跳过测试用嵌套值：array(2) [ array(1)[ map(1){"k": 42} ], nil ]。
fn nested_array_value_() -> Vec<u8> {
    let mut bytes = vec![0x92u8, 0x91u8, 0x81u8];
    bytes.extend(str_bytes_("k"));
    bytes.push(0x2au8);
    bytes.push(0xc0u8);
    bytes
}

/// 跳过测试用嵌套值：map(2) { "a": array(2)[1,2], "b": "hi" }。
fn nested_map_value_() -> Vec<u8> {
    let mut bytes = vec![0x82u8];
    bytes.extend(str_bytes_("a"));
    bytes.push(0x92u8);
    bytes.push(0x01u8);
    bytes.push(0x02u8);
    bytes.extend(str_bytes_("b"));
    bytes.extend(str_bytes_("hi"));
    bytes
}

/// 未知字段（MapTag）wire：在两个已知字段之间插入嵌套 array/map 未知字段。
fn wire_unknown_skip_map_tag_() -> Vec<u8> {
    let unknown_a = unknown_message_tag_();
    let unknown_b = (0u32..=0xffffu32)
        .find(|tag| !MESSAGE_TAGS.contains(tag) && *tag != unknown_a)
        .expect("u16 值域内一定存在第二个未知字段 tag");
    let mut bytes = vec![0x86u8];
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(1u64));
    bytes.extend(tag_bytes_(unknown_a, MESSAGE_TAG_WIDTH));
    bytes.extend(nested_array_value_());
    bytes.extend(tag_bytes_(MESSAGE_TAGS[1], MESSAGE_TAG_WIDTH));
    bytes.extend(str_bytes_("hi"));
    bytes.extend(tag_bytes_(unknown_b, MESSAGE_TAG_WIDTH));
    bytes.extend(nested_map_value_());
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(str_bytes_("a"));
    bytes.extend(str_bytes_("b"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[3], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[0], KIND_TAG_WIDTH));
    bytes.push(0xc0u8);
    bytes
}

/// 未知字段名（MapName）wire：id 与 title 之间插入一个未知字段名 + 嵌套数组。
fn wire_unknown_skip_map_name_() -> Vec<u8> {
    let mut bytes = vec![0x85u8];
    bytes.extend(str_bytes_("id"));
    bytes.extend(u64_bytes_(1u64));
    bytes.extend(str_bytes_("extra"));
    bytes.extend(nested_array_value_());
    bytes.extend(str_bytes_("title"));
    bytes.extend(str_bytes_("hi"));
    bytes.extend(str_bytes_("tags"));
    bytes.push(0x92u8);
    bytes.extend(str_bytes_("a"));
    bytes.extend(str_bytes_("b"));
    bytes.extend(str_bytes_("kind"));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[0], KIND_TAG_WIDTH));
    bytes.push(0xc0u8);
    bytes
}

/// 重复 `id` 字段（MapTag）wire：id 先 1 后 99，其余字段正常。
fn wire_duplicate_id_() -> Vec<u8> {
    let mut bytes = vec![0x85u8];
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(1u64));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[1], MESSAGE_TAG_WIDTH));
    bytes.extend(str_bytes_("hi"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(str_bytes_("a"));
    bytes.extend(str_bytes_("b"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[3], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[0], KIND_TAG_WIDTH));
    bytes.push(0xc0u8);
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(99u64));
    bytes
}

/// 字段顺序颠倒（title 在 id 之前）的 MapTag wire。
fn wire_title_before_id_() -> Vec<u8> {
    let mut bytes = vec![0x84u8];
    bytes.extend(tag_bytes_(MESSAGE_TAGS[1], MESSAGE_TAG_WIDTH));
    bytes.extend(str_bytes_("hi"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(1u64));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(str_bytes_("a"));
    bytes.extend(str_bytes_("b"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[3], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[0], KIND_TAG_WIDTH));
    bytes.push(0xc0u8);
    bytes
}

/// `id` 换成给定值的 Unit 样本。
fn sample_unit_with_id_(id: u64) -> Message {
    let mut sample = sample_unit_();
    sample.id_ = id;
    sample
}

/// 验证 1 字节窗口的同步编码 → 同步解码往返。
/// Verify one-byte-window sync encode then sync decode round-trip.
///
/// - 目标 / Goal：产品机在 1 字节输出窗口下写出完整 MP wire，在 1 字节输入
///   窗口（`BufReader` capacity = 1）下解回同一用户类型。
///   / The encoders writes the full MP wire through a 1-byte output window and the
///   decoder reads it back through a 1-byte input window (`BufReader` capacity 1).
/// - 手段 / Method：对 Unit / Num 两个样本分别编码、解码。
///   / Encode and decode both the Unit and Num samples.
/// - 判定 / Criteria：两个样本的同步编码字节等于手写 wire；解码输出等于样本。
///   / The sync bytes equal the hand-written wire and the decoded output equals the
///   sample.
#[test]
fn sync_one_byte_window_roundtrip_() {
    for (sample, expected_wire) in [
        (sample_unit_(), wire_unit_()),
        (sample_num_(), wire_num_()),
        (sample_tags16_(), wire_tags16_()),
    ] {
        let bytes = encode_sync_bytes_(&sample, &map_tag_config_()).expect("同步编码不应失败");
        assert_eq!(bytes, expected_wire);
        let decoded = decode_sync_bytes_(&bytes, &map_tag_config_()).expect("同步解码不应失败");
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
/// - 手段 / Method：先取同步字节，再用异步编码生成字节、用异步解码解析。
///   / Take the sync bytes, then run async encode and async decode.
/// - 判定 / Criteria：异步编码字节 == 同步编码字节；异步解码输出 == 同步输出。
///   / Async encode bytes equal sync bytes and async decode output equals sync
///   output.
#[test]
fn async_matches_sync_() {
    for sample in [sample_unit_(), sample_num_(), sample_tags16_()] {
        let sync_bytes = encode_sync_bytes_(&sample, &map_tag_config_()).expect("同步编码不应失败");
        let async_bytes =
            encode_async_bytes_(&sample, &map_tag_config_()).expect("异步编码不应失败");
        assert_eq!(async_bytes, sync_bytes);
        let sync_decoded =
            decode_sync_bytes_(&sync_bytes, &map_tag_config_()).expect("同步解码不应失败");
        let async_decoded =
            decode_async_bytes_(&sync_bytes, &map_tag_config_()).expect("异步解码不应失败");
        assert_eq!(async_decoded, sync_decoded);
        assert_eq!(async_decoded, sample);
    }
}

/// 验证 wire 结构的逐字节断言。
/// Verify the wire structure byte-for-byte.
///
/// - 目标 / Goal：`Message` 是 map(4) 头 `0x84` + 4 个 u16 tag（`0xcd`+2B）；
///   `kind` 是 union `0x92` + u32 variant tag（`0xce`+4B）+ payload
///   （Unit 为 `0xc0`，Num 为 u64）；`tags` 是 array 头 + str 头。
///   / `Message` is a map(4) header `0x84` plus four u16 tags (`0xcd`+2B), the
///   `kind` union is `0x92` plus a u32 variant tag (`0xce`+4B) and payload
///   (`0xc0` for Unit, u64 for Num), and `tags` is an array header plus str heads.
/// - 手段 / Method：对两个样本分别取同步编码结果。
///   / Take the sync encoding of both samples.
/// - 判定 / Criteria：与手写 wire 逐字节相等（含 tag 值、头、payload）。
///   / They equal the hand-written wire byte-for-byte (tags, headers, payload).
#[test]
fn wire_exact_bytes_() {
    assert_eq!(
        encode_sync_bytes_(&sample_unit_(), &map_tag_config_()).expect("同步编码不应失败"),
        wire_unit_()
    );
    assert_eq!(
        encode_sync_bytes_(&sample_num_(), &map_tag_config_()).expect("同步编码不应失败"),
        wire_num_()
    );
    assert_eq!(
        encode_sync_bytes_(&sample_tags16_(), &map_tag_config_()).expect("同步编码不应失败"),
        wire_tags16_()
    );
}

/// 验证未知字段 tag 的错误类别与绝对偏移。
/// Verify the unknown field tag error kind and absolute offset.
///
/// - 目标 / Goal：map 头后的未知 u16 tag 由 parser 报 `UnknownField`，产品机给出
///   绝对偏移（map 头 1 字节 + tag 3 字节 = 4）。
///   / An unknown u16 tag after the map header yields `UnknownField` and the
///   product machine reports the absolute offset (1 header byte + 3 tag bytes = 4).
/// - 手段 / Method：构造 `[0x84, 0xcd, 0x11, 0x22]`（tag 值动态选未知值）并解码。
///   / Build `[0x84, 0xcd, ...]` with a dynamically chosen unknown tag and decode.
/// - 判定 / Criteria：错误种类为 `Message(UnknownField)`，`sum() == 4`。
///   / The kind is `Message(UnknownField)` and `sum() == 4`.
#[test]
fn error_unknown_field_() {
    let unknown_tag = (0u32..=0xffffu32)
        .find(|tag| !MESSAGE_TAGS.contains(tag))
        .expect("u16 值域内一定存在未知字段 tag");
    let mut bytes = vec![0x84u8];
    bytes.extend(tag_bytes_(unknown_tag, MESSAGE_TAG_WIDTH));
    match decode_sync_bytes_(&bytes, &map_tag_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Message(TrMessageError::UnknownField)
            );
            assert_eq!(error.sum(), 4usize);
        }
        other => panic!("期望 UnknownField，实际 {other:?}"),
    }
}

/// 验证未知 variant tag 的错误类别与绝对偏移。
/// Verify the unknown variant tag error kind and absolute offset.
///
/// - 目标 / Goal：union 里的未知 u32 variant tag 由子机报 `UnknownVariant`，
///   父机原样上抛，绝对偏移为 tag 结束处（22）。
///   / An unknown u32 variant tag in the union yields `UnknownVariant` via the
///   child, propagated by the parent, with absolute offset 22 (end of the tag).
/// - 手段 / Method：构造到 `kind` union 头的完整前缀 + 未知 u32 tag。
///   / Build the full prefix up to the kind union header plus an unknown u32 tag.
/// - 判定 / Criteria：错误种类为 `Message(UnknownVariant)`，`sum() == 22`。
///   / The kind is `Message(UnknownVariant)` and `sum() == 22`.
#[test]
fn error_unknown_variant_() {
    let unknown_tag = (0u32..)
        .find(|tag| !KIND_TAGS.contains(tag))
        .expect("存在未知 variant tag");
    let mut bytes = prefix_until_kind_union_();
    bytes.extend(tag_bytes_(unknown_tag, KIND_TAG_WIDTH));
    match decode_sync_bytes_(&bytes, &map_tag_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Message(TrMessageError::UnknownVariant)
            );
            assert_eq!(error.sum(), 22usize);
        }
        other => panic!("期望 UnknownVariant，实际 {other:?}"),
    }
}

/// 验证字段 tag 宽度 marker 错误。
/// Verify the wrong field-tag width marker error.
///
/// - 目标 / Goal：u16 key 位置写入 u32 marker（`0xce`）时，token 层在 marker 处
///   报 `Token(InvalidTag)`，绝对偏移 1。
///   / Writing a u32 marker (`0xce`) where a u16 key marker is expected yields
///   `Token(InvalidTag)` at the marker, absolute offset 1.
/// - 手段 / Method：把合法 Unit wire 的第 2 字节（首个字段 tag marker）改成 `0xce`。
///   / Replace the second byte (first field tag marker) of the valid Unit wire with
///   `0xce`.
/// - 判定 / Criteria：错误种类为 `Token(InvalidTag)`，`sum() == 1`。
///   / The kind is `Token(InvalidTag)` and `sum() == 1`.
#[test]
fn error_field_tag_width_marker_() {
    let mut bytes = wire_unit_();
    bytes[1] = 0xceu8;
    match decode_sync_bytes_(&bytes, &map_tag_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag)
            );
            assert_eq!(error.sum(), 1usize);
        }
        other => panic!("期望 InvalidTag，实际 {other:?}"),
    }
}

/// 验证截断输入的错误定位。
/// Verify the truncated-input error location.
///
/// - 目标 / Goal：输入在字段 tag 中间结束时，驱动按 token 层截断语义报
///   `Token(UnexpectedEof)`，偏移为已消费字节数（3）。
///   / When input ends in the middle of a field tag, the driver reports
///   `Token(UnexpectedEof)` with offset equal to the consumed bytes (3).
/// - 手段 / Method：构造 `[0x84, 0xcd, 0x00]`（map 头 + tag marker + 1 个 tag 字节）。
///   / Build `[0x84, 0xcd, 0x00]` (map header + tag marker + one tag byte).
/// - 判定 / Criteria：错误种类为 `Token(UnexpectedEof)`，`read() == 0`、
///   `sum() == 3`。
///   / The kind is `Token(UnexpectedEof)`, `read() == 0` and `sum() == 3`.
#[test]
fn error_truncated_() {
    let bytes = [0x84u8, 0xcdu8, 0x00u8];
    match decode_sync_bytes_(&bytes, &map_tag_config_()) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Token(MpDecodeKind::UnexpectedEof)
            );
            assert_eq!(error.read(), 0usize);
            assert_eq!(error.sum(), 3usize);
        }
        other => panic!("期望 UnexpectedEof，实际 {other:?}"),
    }
}

/// 验证 MapName 布局（map 头 + MP str 字段名 key）的往返与 wire。
/// Verify the MapName layout (map header + MP str field-name keys).
///
/// - 目标 / Goal：同一用户类型在 MapName 布局下编码为「map 头 + str 字段名」，
///   1 字节窗口同步/真实异步往返一致。
///   / The same user type encodes as map header plus str field names; one-byte
///   sync and real async round-trips agree.
/// - 手段 / Method：用 `MpFormatConfig::map_name_default()` 编码 Unit 样本，
///   与手写 wire 比较，再同步/异步解码回样本。
///   / Encode the Unit sample with `MpFormatConfig::map_name_default()`, compare
///   with hand-written wire, then sync/async decode back.
/// - 判定 / Criteria：layout 为 `MapName`；编码字节等于手写 wire；解码等于输入。
///   / layout is `MapName`; bytes equal the hand-written wire; decode equals input.
#[test]
fn map_name_layout_roundtrip_() {
    let config = MpFormatConfig::map_name_default();
    assert_eq!(config.layout, MpStructLayout::MapName);
    let sample = sample_unit_();
    let bytes = encode_sync_bytes_(&sample, &config).expect("MapName 同步编码不应失败");
    assert_eq!(bytes, wire_unit_map_name_());
    let decoded = decode_sync_bytes_(&bytes, &config).expect("MapName 同步解码不应失败");
    assert_eq!(decoded, sample);
    let async_bytes = encode_async_bytes_(&sample, &config).expect("MapName 异步编码不应失败");
    assert_eq!(async_bytes, bytes);
    let async_decoded = decode_async_bytes_(&bytes, &config).expect("MapName 异步解码不应失败");
    assert_eq!(async_decoded, decoded);
}

/// 验证 Array 布局（array 头 + 位置 key，wire 无 key 字节）的往返与 wire。
/// Verify the Array layout (array header + positional key without key bytes).
///
/// - 目标 / Goal：位置布局按声明顺序写值，1 字节窗口同步/真实异步往返一致。
///   / Positional layout writes values in declaration order; one-byte sync and
///   real async round-trips agree.
/// - 手段 / Method：手写 `MessageGen` 实现的是 `OptionRepr::Absent`（`opt_` 为
///   `None` 时少写一个位置），因此本用例显式用
///   `array_default().with_option_repr(OptionRepr::Absent)` 编码 Unit 样本，与手写
///   wire 比较，再同步/异步解码；Array+Null 的位置洞语义由
///   `array_layout_option_null_holes_` 覆盖。
///   / The hand-written `MessageGen` implements `OptionRepr::Absent` (it omits a
///   position when `opt_` is `None`), so this case explicitly uses
///   `array_default().with_option_repr(OptionRepr::Absent)` to encode the Unit
///   sample, compares with the hand-written wire, then sync/async decodes it;
///   Array+Null positional holes are covered by
///   `array_layout_option_null_holes_`.
/// - 判定 / Criteria：layout 为 `Array`；编码字节等于手写 wire（无 key 字节）；
///   解码等于输入。
///   / layout is `Array`; bytes equal the hand-written wire (no key bytes);
///   decode equals input.
#[test]
fn array_layout_roundtrip_() {
    let config = MpFormatConfig::array_default().with_option_repr(OptionRepr::Absent);
    assert_eq!(config.layout, MpStructLayout::Array);
    assert_eq!(config.message.option_repr, OptionRepr::Absent);
    let sample = sample_unit_();
    let bytes = encode_sync_bytes_(&sample, &config).expect("Array 同步编码不应失败");
    assert_eq!(bytes, wire_unit_array_());
    let decoded = decode_sync_bytes_(&bytes, &config).expect("Array 同步解码不应失败");
    assert_eq!(decoded, sample);
    let async_bytes = encode_async_bytes_(&sample, &config).expect("Array 异步编码不应失败");
    assert_eq!(async_bytes, bytes);
    let async_decoded = decode_async_bytes_(&bytes, &config).expect("Array 异步解码不应失败");
    assert_eq!(async_decoded, decoded);
}

/// 验证 `OptionRepr::Null` 与 `OptionRepr::Absent` 的编码/解码语义。
/// Verify `OptionRepr::Null` and `OptionRepr::Absent` semantics.
///
/// - 目标 / Goal：`Option<u64>` 在 `Null` 下 `None` 写 nil `0xc0` 并解回
///   `Some(None)`；`Some(v)` 解回 `Some(Some(v))`；`Absent` 下 `None` 字段不出现在
///   wire（map count 少 1）。
///   / Under `Null`, `None` writes nil `0xc0` and decodes to `Some(None)`, while
///   `Some(v)` decodes to `Some(Some(v))`; under `Absent`, a `None` field does not
///   appear on the wire (map count is one less).
/// - 手段 / Method：分别用 `Null` / `Absent` 配置编码样本、比较 wire、同步/异步
///   解码。
///   / Encode samples with `Null` / `Absent` configs, compare wire, and sync/async
///   decode.
/// - 判定 / Criteria：`Null` 的 wire 含 `0xc0` 且 count 为 5；`Absent` 的 wire
///   count 为 4 且不含 `opt` tag；两侧解码结果都等于输入。
///   / The `Null` wire contains `0xc0` with count 5; the `Absent` wire has count 4
///   and no `opt` tag; both decode back to the input.
#[test]
fn option_repr_null_roundtrip_() {
    let null_config = MpFormatConfig::map_tag_default().with_option_repr(OptionRepr::Null);
    assert_eq!(null_config.message.option_repr, OptionRepr::Null);

    let sample_null = sample_opt_null_();
    let null_bytes = encode_sync_bytes_(&sample_null, &null_config).expect("nil 编码不应失败");
    assert_eq!(null_bytes, wire_opt_null_());
    assert_eq!(null_bytes[0], 0x85u8);
    assert_eq!(null_bytes[null_bytes.len() - 1usize], 0xc0u8);
    assert_eq!(
        decode_sync_bytes_(&null_bytes, &null_config).expect("nil 同步解码不应失败"),
        sample_null
    );
    assert_eq!(
        encode_async_bytes_(&sample_null, &null_config).expect("nil 异步编码不应失败"),
        null_bytes
    );
    assert_eq!(
        decode_async_bytes_(&null_bytes, &null_config).expect("nil 异步解码不应失败"),
        sample_null
    );

    let sample_some = sample_opt_some_();
    let some_bytes = encode_sync_bytes_(&sample_some, &null_config).expect("Some 编码不应失败");
    assert_eq!(some_bytes, wire_opt_some_());
    assert_eq!(
        decode_sync_bytes_(&some_bytes, &null_config).expect("Some 同步解码不应失败"),
        sample_some
    );

    let absent_config = MpFormatConfig::map_tag_default();
    assert_eq!(absent_config.message.option_repr, OptionRepr::Absent);
    let absent_sample = sample_num_();
    let absent_bytes =
        encode_sync_bytes_(&absent_sample, &absent_config).expect("Absent 编码不应失败");
    assert_eq!(absent_bytes, wire_num_());
    assert_eq!(absent_bytes[0], 0x84u8);
    let opt_tag = tag_bytes_(MESSAGE_TAGS[MESSAGE_FIELD_OPT], MESSAGE_TAG_WIDTH);
    assert!(
        !absent_bytes
            .windows(opt_tag.len())
            .any(|window| window == opt_tag.as_slice()),
        "Absent 时不应出现 opt 字段 tag"
    );
    assert_eq!(
        decode_sync_bytes_(&absent_bytes, &absent_config).expect("Absent 同步解码不应失败"),
        absent_sample
    );
    assert_eq!(
        encode_async_bytes_(&absent_sample, &absent_config).expect("Absent 异步编码不应失败"),
        absent_bytes
    );
}

/// 验证 MapName 布局下未知字段名的错误类别与绝对偏移。
/// Verify the unknown field name error under the MapName layout.
///
/// - 目标 / Goal：map 头 + 未知 str 字段名时 parser 报 `UnknownField`，绝对偏移
///   为 map 头 1 字节 + 字段名 `0xa4 + 4 字节` = 6。
///   / An unknown str field name after the map header yields `UnknownField` with
///   absolute offset 6 (1 header byte + `0xa4` + 4 name bytes).
/// - 手段 / Method：构造 `[0x84] + str "nope"`，用 MapName 配置解码。
///   / Build `[0x84] + str "nope"` and decode with the MapName config.
/// - 判定 / Criteria：错误种类为 `Message(UnknownField)`，`sum() == 6`。
///   / The kind is `Message(UnknownField)` and `sum() == 6`.
#[test]
fn error_map_name_unknown_field_() {
    let config = MpFormatConfig::map_name_default();
    let mut bytes = vec![0x84u8];
    bytes.extend(str_bytes_("nope"));
    match decode_sync_bytes_(&bytes, &config) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Message(TrMessageError::UnknownField)
            );
            assert_eq!(error.sum(), 6usize);
        }
        other => panic!("期望 UnknownField，实际 {other:?}"),
    }
}

/// 验证 Array 布局下元素类型不符的错误类别与绝对偏移。
/// Verify the element type mismatch error under the Array layout.
///
/// - 目标 / Goal：位置布局第一个字段应为 u64，却出现 str 头 `0xa1` → token 层
///   报 `Token(InvalidTag)`，绝对偏移为 array 头之后的 1。
///   / The first positional field should be u64 but a str head `0xa1` appears, so
///   the token layer reports `Token(InvalidTag)` at offset 1 after the array header.
/// - 手段 / Method：构造 `[0x84, 0xa1, 'a']`，用 Array 配置解码。
///   / Build `[0x84, 0xa1, b'a']` and decode with the Array config.
/// - 判定 / Criteria：错误种类为 `Token(InvalidTag)`，`sum() == 1`。
///   / The kind is `Token(InvalidTag)` and `sum() == 1`.
#[test]
fn error_array_type_mismatch_() {
    let config = MpFormatConfig::array_default();
    let bytes = [0x94u8, 0xa1u8, b'a'];
    match decode_sync_bytes_(&bytes, &config) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag)
            );
            assert_eq!(error.sum(), 1usize);
        }
        other => panic!("期望 InvalidTag，实际 {other:?}"),
    }
}

/// 验证 `UnknownPolicy::Skip` 遇到嵌套 array/map 未知字段时的跳值与跨窗口续读。
/// Verify `UnknownPolicy::Skip` skips unknown fields whose values are nested
/// arrays/maps, resuming across one-byte windows.
///
/// - 目标 / Goal：MapTag 布局下，未知字段的值是嵌套 array/map 时，token 层
///   `SkipValue` 恰好跳过一个完整 MP 值（跨 1 字节窗口保留状态），输出不含未知
///   字段。
///   / Under MapTag, when an unknown field's value is a nested array/map,
///   `SkipValue` skips exactly one complete MP value (state survives 1-byte
///   windows) and the output excludes the unknown fields.
/// - 手段 / Method：构造 `0x86` map，未知字段 A 的值为
///   `array(2)[array(1)[map(1){"k":42}], nil]`、B 的值为
///   `map(2){"a": array(2)[1,2], "b": "hi"}`，用 `unknown=Skip` 配置做 1 字节
///   同步解码与真实异步解码。
///   / Build a `0x86` map whose unknown A is
///   `array(2)[array(1)[map(1){"k":42}], nil]` and unknown B is
///   `map(2){"a": array(2)[1,2], "b": "hi"}`, then decode with `unknown=Skip`
///   through a 1-byte sync window and real async.
/// - 判定 / Criteria：同步/异步解码结果都等于 4 字段样本（未知字段不落槽）；异步
///   与同步一致。
///   / Both decodes equal the 4-field sample (unknown fields leave no slot), and
///   async equals sync.
#[test]
fn unknown_field_skip_() {
    let config = policy_config_(
        MpStructLayout::MapTag,
        OrderPolicy::Any,
        UnknownPolicy::Skip,
        DuplicatePolicy::Error,
    );
    let wire = wire_unknown_skip_map_tag_();
    let expected = sample_unit_();
    let decoded = decode_sync_bytes_(&wire, &config).expect("Skip 同步解码不应失败");
    assert_eq!(decoded, expected);
    let async_decoded = decode_async_bytes_(&wire, &config).expect("Skip 异步解码不应失败");
    assert_eq!(async_decoded, decoded);
}

/// 验证 MapName 布局下未知字段名 + `SkipValue` 的 1 字节窗口解码。
/// Verify unknown field names with `SkipValue` under the MapName layout.
///
/// - 目标 / Goal：MapName 布局中未知字段名（MP str）后的值被完整跳过，输出不含
///   该字段，1 字节窗口可续读。
///   / Under MapName, the value after an unknown str field name is skipped
///   completely; the output excludes it and 1-byte windows resume correctly.
/// - 手段 / Method：构造 `0x85` map，在 id 与 title 之间插入 `"extra"` +
///   `array(2)[array(1)[map(1){"k":42}], nil]`，用 `unknown=Skip` 的 MapName 配置
///   做同步/异步解码。
///   / Build a `0x85` map, insert `"extra"` +
///   `array(2)[array(1)[map(1){"k":42}], nil]` between id and title, and decode
///   sync/async with a MapName config using `unknown=Skip`.
/// - 判定 / Criteria：解码结果等于 4 字段样本；异步与同步一致。
///   / The decoded result equals the 4-field sample and async equals sync.
#[test]
fn unknown_field_skip_map_name_() {
    let config = policy_config_(
        MpStructLayout::MapName,
        OrderPolicy::Any,
        UnknownPolicy::Skip,
        DuplicatePolicy::Error,
    );
    let wire = wire_unknown_skip_map_name_();
    let expected = sample_unit_();
    let decoded = decode_sync_bytes_(&wire, &config).expect("MapName Skip 同步解码不应失败");
    assert_eq!(decoded, expected);
    let async_decoded = decode_async_bytes_(&wire, &config).expect("MapName Skip 异步解码不应失败");
    assert_eq!(async_decoded, decoded);
}

/// 验证 `DuplicatePolicy::First`：重复字段保留第一次的值。
/// Verify `DuplicatePolicy::First` keeps the first occurrence's value.
///
/// - 目标 / Goal：同一字段出现两次时保留首值，第二次的值被 `SkipValue` 跳过。
///   / When a field appears twice, the first value is kept and the second is
///   skipped via `SkipValue`.
/// - 手段 / Method：构造 `id=1` 与末尾 `id=99` 的 MapTag wire，用
///   `duplicate=First` 做 1 字节同步解码。
///   / Build a MapTag wire with `id=1` and a trailing `id=99`, then decode through
///   a 1-byte sync window with `duplicate=First`.
/// - 判定 / Criteria：解码结果的 `id` 为 1，其余字段与原样本一致。
///   / The decoded `id` is 1 and the remaining fields equal the original sample.
#[test]
fn duplicate_first_() {
    let config = policy_config_(
        MpStructLayout::MapTag,
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::First,
    );
    let decoded = decode_sync_bytes_(&wire_duplicate_id_(), &config)
        .expect("Duplicate First 同步解码不应失败");
    assert_eq!(decoded, sample_unit_());
    assert_eq!(decoded.id_, 1u64);
}

/// 验证 `DuplicatePolicy::Last`：重复字段保留最后一次的值。
/// Verify `DuplicatePolicy::Last` keeps the last occurrence's value.
///
/// - 目标 / Goal：同一字段出现两次时清空旧值并覆盖为新值。
///   / When a field appears twice, the old value is cleared and overwritten.
/// - 手段 / Method：构造 `id=1` 与末尾 `id=99` 的 MapTag wire，用
///   `duplicate=Last` 做 1 字节同步解码。
///   / Build a MapTag wire with `id=1` and a trailing `id=99`, then decode through
///   a 1-byte sync window with `duplicate=Last`.
/// - 判定 / Criteria：解码结果的 `id` 为 99，其余字段与原样本一致。
///   / The decoded `id` is 99 and the remaining fields equal the original sample.
#[test]
fn duplicate_last_() {
    let config = policy_config_(
        MpStructLayout::MapTag,
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::Last,
    );
    let decoded = decode_sync_bytes_(&wire_duplicate_id_(), &config)
        .expect("Duplicate Last 同步解码不应失败");
    assert_eq!(decoded, sample_unit_with_id_(99u64));
    assert_eq!(decoded.id_, 99u64);
}

/// 验证 `OrderPolicy::Fixed` 的字段顺序违规与绝对偏移。
/// Verify the `OrderPolicy::Fixed` field-order violation and absolute offset.
///
/// - 目标 / Goal：`title` 出现在 `id` 之前时，parser 报 `OrderViolation`，产品机
///   给出字段 key 结束处的绝对偏移；同一 wire 在 `order=Any` 下可成功解码。
///   / When `title` precedes `id`, the parser reports `OrderViolation` with the
///   absolute offset at the end of the field key; the same wire decodes fine with
///   `order=Any`.
/// - 手段 / Method：构造 title→id→tags→kind 的 MapTag wire，分别用
///   `order=Fixed` 与 `order=Any` 做 1 字节同步解码。
///   / Build a MapTag wire ordered title→id→tags→kind and decode it through 1-byte
///   sync windows with `order=Fixed` and `order=Any`.
/// - 判定 / Criteria：Fixed 下为 `Message(OrderViolation)` 且 `sum() == 10`
///   （map 头 1 + title key 3 + title 值 3 + id key 3）；Any 下解码结果等于
///   4 字段样本。
///   / Fixed yields `Message(OrderViolation)` with `sum() == 10` (1 map header +
///   3 title key + 3 title value + 3 id key); Any decodes to the 4-field sample.
#[test]
fn order_fixed_violation_() {
    let wire = wire_title_before_id_();
    let fixed_config = policy_config_(
        MpStructLayout::MapTag,
        OrderPolicy::Fixed,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
    );
    match decode_sync_bytes_(&wire, &fixed_config) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Message(TrMessageError::OrderViolation)
            );
            assert_eq!(error.sum(), 10usize);
        }
        other => panic!("期望 OrderViolation，实际 {other:?}"),
    }
    let any_config = policy_config_(
        MpStructLayout::MapTag,
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
    );
    let decoded = decode_sync_bytes_(&wire, &any_config).expect("order=Any 解码不应失败");
    assert_eq!(decoded, sample_unit_());
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 边界用例：大容器头 / 位置洞 / 策略边界 / 异步错误 / Skip 边界
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 按布局与四种消息策略组装格式配置（含 `option_repr`）。
fn policy_config_with_option_(
    layout: MpStructLayout,
    order: OrderPolicy,
    unknown: UnknownPolicy,
    duplicate: DuplicatePolicy,
    option_repr: OptionRepr,
) -> MpFormatConfig {
    MpFormatConfig::new(
        layout,
        MessageConfig {
            order,
            unknown,
            duplicate,
            option_repr,
        },
    )
}

/// 通用异步解码：返回 parser 的 `Output`（错误为结构化类型）。
fn decode_async_generic_output_<P: TrMessageDecoder>(
    mut parser: P,
    bytes: &[u8],
    config: &MpFormatConfig,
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

// -- map16 计数样本 ----------------------------------------------------------

/// `CountingParser` 的解码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CountingDecodeState {
    Start,
    Fields,
    Value,
    Done,
}

/// 计数用 parser：接受任意 MapTag struct，统计字段数。
#[derive(Debug)]
struct CountingParser {
    state_: CountingDecodeState,
    count_: u64,
}

impl CountingParser {
    fn new_() -> Self {
        CountingParser {
            state_: CountingDecodeState::Start,
            count_: 0u64,
        }
    }
}

impl TrMessageDecoder for CountingParser {
    type Output = u64;

    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (CountingDecodeState::Start, TokenEvent::StructBegin { count }) => {
                if let Some(count) = count
                    && count != COUNT16_FIELD_COUNT
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = CountingDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (CountingDecodeState::Fields, TokenEvent::FieldKey(_)) => {
                self.state_ = CountingDecodeState::Value;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (
                CountingDecodeState::Value,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(_),
                },
            ) => {
                self.count_ += 1u64;
                self.state_ = CountingDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (CountingDecodeState::Fields, TokenEvent::StructEnd) => {
                self.state_ = CountingDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<u64, Self> {
        if self.state_ == CountingDecodeState::Done {
            Ok(self.count_)
        } else {
            Err(self)
        }
    }
}

/// 16 字段计数的字段个数。
const COUNT16_FIELD_COUNT: usize = 16usize;
/// 16 字段计数的字段名（MapName 不用，但 `FieldRef` 需要）。
const COUNT16_FIELD_NAMES: [&str; COUNT16_FIELD_COUNT] = [
    "f0", "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12", "f13", "f14",
    "f15",
];

/// 计数用 generator：写 16 个 `u64` 字段（触发 map16 头）。
struct CountingGen {
    state_: CountingEncodeState,
    cursor_: usize,
}

/// 计数 generator 状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CountingEncodeState {
    Start,
    Fields,
    Done,
}

impl CountingGen {
    fn new_() -> Self {
        CountingGen {
            state_: CountingEncodeState::Start,
            cursor_: 0usize,
        }
    }
}

impl TrMessageEncoder<'static> for CountingGen {
    type Value = ();
    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'static> {
        match self.state_ {
            CountingEncodeState::Start => EncodeAction::WriteStructBegin {
                count: COUNT16_FIELD_COUNT,
                key_width: Self::TAG_WIDTH,
            },
            CountingEncodeState::Fields => {
                if self.cursor_ < COUNT16_FIELD_COUNT {
                    EncodeAction::WriteField {
                        field: FieldRef {
                            index: self.cursor_,
                            name: COUNT16_FIELD_NAMES[self.cursor_],
                            tag: self.cursor_ as u32,
                        },
                        key_width: Self::TAG_WIDTH,
                        kind: TokenKind::U64,
                        value: EncodeValue::U64(self.cursor_ as u64),
                    }
                } else {
                    EncodeAction::WriteStructEnd
                }
            }
            CountingEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (CountingEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = CountingEncodeState::Fields;
            }
            (CountingEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (CountingEncodeState::Fields, EncodeAck::StructEnd) => {
                self.state_ = CountingEncodeState::Done;
            }
            _ => {}
        }
    }
}

/// 16 字段 MapTag wire（map16 头 `0xde 00 10`）。
fn wire_count16_() -> Vec<u8> {
    let mut bytes = vec![0xdeu8, 0x00u8, 0x10u8];
    for index in 0u32..16u32 {
        bytes.extend(tag_bytes_(index, MESSAGE_TAG_WIDTH));
        bytes.push(index as u8);
    }
    bytes
}

/// 验证 map16 大容器头的 1 字节 sync/async 往返。
/// Verify the map16 header for a 16-field struct through 1-byte sync/async.
///
/// - 目标 / Goal：16 个字段触发 `0xde 00 10`（map16）头，产品机在 1 字节窗口
///   下正确写出/读入多字节容器头并继续字段循环。
///   / 16 fields trigger the `0xde 00 10` map16 header; the product machine
///   writes/reads the multi-byte header correctly through 1-byte windows.
/// - 手段 / Method：`CountingGen` 写 16 个 `u64` 字段，`CountingParser` 统计
///   字段数；1 字节 sync 与 async 各往返一次。
///   / `CountingGen` writes 16 u64 fields and `CountingParser` counts them; run
///   one 1-byte sync and one async round-trip.
/// - 判定 / Criteria：wire 以 `0xde 0x00 0x10` 开头且逐字节等于手写 wire；sync
///   与 async 解码字段数均为 16。
///   / Wire starts with `0xde 0x00 0x10` and equals the hand-written wire; both
///   decoders count 16 fields.
#[test]
fn map16_header_roundtrip_() {
    let config = map_tag_config_();
    let mut generator = CountingGen::new_();
    let wire = encode_sync_generic_(&mut generator, &config).expect("map16 同步编码不应失败");
    assert_eq!(wire, wire_count16_());
    assert_eq!(&wire[..3usize], &[0xdeu8, 0x00u8, 0x10u8]);
    let decoded = decode_sync_generic_(CountingParser::new_(), &wire, &config)
        .expect("map16 同步解码不应失败");
    assert_eq!(decoded, 16u64);

    let mut async_generator = CountingGen::new_();
    let async_wire =
        encode_async_generic_bytes_(&mut async_generator, &config).expect("map16 异步编码不应失败");
    assert_eq!(async_wire, wire);
    let async_decoded = decode_async_generic_output_(CountingParser::new_(), &wire, &config)
        .expect("map16 异步解码不应失败");
    assert_eq!(async_decoded, 16u64);
}

// -- Array 布局 + OptionRepr::Null 的位置洞 ----------------------------------

/// 位置洞样本：Array 布局 + `OptionRepr::Null`，两个可选字段以 nil 占位。
#[derive(Clone, Debug, PartialEq, Eq)]
struct HoleMessage {
    head_: u64,
    first_: Option<u64>,
    second_: Option<u64>,
    tail_: u64,
}

/// 位置洞样本的解码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoleDecodeState {
    Start,
    Fields,
    Head,
    First,
    Second,
    Tail,
    Done,
}

/// 位置洞样本的 parser（Array 布局，按 `FieldKey::Index` 匹配位置）。
#[derive(Debug)]
struct HoleParser {
    state_: HoleDecodeState,
    head_: Option<u64>,
    first_: Option<u64>,
    second_: Option<u64>,
    tail_: Option<u64>,
    output_: Option<HoleMessage>,
}

impl HoleParser {
    fn new_() -> Self {
        HoleParser {
            state_: HoleDecodeState::Start,
            head_: None,
            first_: None,
            second_: None,
            tail_: None,
            output_: None,
        }
    }
}

impl TrMessageDecoder for HoleParser {
    type Output = HoleMessage;

    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (HoleDecodeState::Start, TokenEvent::StructBegin { count }) => {
                if let Some(count) = count
                    && count != HOLE_FIELD_COUNT
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = HoleDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (HoleDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Index(index))) => {
                self.state_ = match index {
                    0usize => HoleDecodeState::Head,
                    1usize => HoleDecodeState::First,
                    2usize => HoleDecodeState::Second,
                    3usize => HoleDecodeState::Tail,
                    _ => return Err(TrMessageError::UnknownField),
                };
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (
                HoleDecodeState::Head,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.head_ = Some(value);
                self.state_ = HoleDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                HoleDecodeState::First,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.first_ = Some(value);
                self.state_ = HoleDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                HoleDecodeState::First,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::Null,
                },
            ) => {
                self.first_ = None;
                self.state_ = HoleDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                HoleDecodeState::Second,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.second_ = Some(value);
                self.state_ = HoleDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                HoleDecodeState::Second,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::Null,
                },
            ) => {
                self.second_ = None;
                self.state_ = HoleDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                HoleDecodeState::Tail,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.tail_ = Some(value);
                self.state_ = HoleDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (HoleDecodeState::Fields, TokenEvent::StructEnd) => {
                let head = self.head_.take().ok_or(TrMessageError::MissingField)?;
                let tail = self.tail_.take().ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(HoleMessage {
                    head_: head,
                    first_: self.first_.take(),
                    second_: self.second_.take(),
                    tail_: tail,
                });
                self.state_ = HoleDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<HoleMessage, Self> {
        match self.output_ {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// 位置洞样本的字段个数。
const HOLE_FIELD_COUNT: usize = 4usize;
/// 位置洞样本的字段名（`FieldRef` 需要；Array 布局不使用 key 字节）。
const HOLE_FIELD_NAMES: [&str; HOLE_FIELD_COUNT] = ["head", "first", "second", "tail"];

/// 位置洞样本的 generator（`None` 写 nil 0xc0 占位）。
struct HoleGen<'v> {
    value_: &'v HoleMessage,
    state_: HoleEncodeState,
    cursor_: usize,
}

/// 位置洞样本的编码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoleEncodeState {
    Start,
    Fields,
    Done,
}

impl<'v> HoleGen<'v> {
    fn new_(value: &'v HoleMessage) -> Self {
        HoleGen {
            value_: value,
            state_: HoleEncodeState::Start,
            cursor_: 0usize,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for HoleGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v HoleMessage = self.value_;
        match self.state_ {
            HoleEncodeState::Start => EncodeAction::WriteStructBegin {
                count: HOLE_FIELD_COUNT,
                key_width: Self::TAG_WIDTH,
            },
            HoleEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: FieldRef {
                        index: 0usize,
                        name: HOLE_FIELD_NAMES[0],
                        tag: 0u32,
                    },
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(value.head_),
                },
                1usize => EncodeAction::WriteField {
                    field: FieldRef {
                        index: 1usize,
                        name: HOLE_FIELD_NAMES[1],
                        tag: 1u32,
                    },
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: match value.first_ {
                        Some(inner) => EncodeValue::U64(inner),
                        None => EncodeValue::Null,
                    },
                },
                2usize => EncodeAction::WriteField {
                    field: FieldRef {
                        index: 2usize,
                        name: HOLE_FIELD_NAMES[2],
                        tag: 2u32,
                    },
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: match value.second_ {
                        Some(inner) => EncodeValue::U64(inner),
                        None => EncodeValue::Null,
                    },
                },
                3usize => EncodeAction::WriteField {
                    field: FieldRef {
                        index: 3usize,
                        name: HOLE_FIELD_NAMES[3],
                        tag: 3u32,
                    },
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(value.tail_),
                },
                _ => EncodeAction::WriteStructEnd,
            },
            HoleEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (HoleEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = HoleEncodeState::Fields;
            }
            (HoleEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (HoleEncodeState::Fields, EncodeAck::StructEnd) => {
                self.state_ = HoleEncodeState::Done;
            }
            _ => {}
        }
    }
}

/// 位置洞样本的期望 wire（fixarray(4) 头 `0x94`）。
fn wire_hole_(head: u64, first: Option<u64>, second: Option<u64>, tail: u64) -> Vec<u8> {
    let mut bytes = vec![0x94u8, head as u8];
    bytes.push(match first {
        Some(value) => value as u8,
        None => 0xc0u8,
    });
    bytes.push(match second {
        Some(value) => value as u8,
        None => 0xc0u8,
    });
    bytes.push(tail as u8);
    bytes
}

/// 验证 Array 布局 + `OptionRepr::Null` 的 nil 占位与位置洞解码。
/// Verify Array layout + `OptionRepr::Null` nil placeholders and positional holes.
///
/// - 目标 / Goal：Array 布局下可选字段不改变元素个数（`None` 写 nil 占位），
///   解码按 `FieldKey::Index` 还原 `None`/`Some(Some(v))` 组合。
///   / Under Array layout optional fields keep the element count (`None` writes a
///   nil placeholder) and decode restores `None` / `Some(Some(v))` combinations.
/// - 手段 / Method：`HoleGen`/`HoleParser` 在 4 个位置（2 个可选）上分别测试
///   none/none、some/none、none/some、some/some；1 字节 sync 编码 + sync/async
///   解码。
///   / Exercise the four optional combinations through `HoleGen`/`HoleParser`
///   with 1-byte sync encode and sync/async decode.
/// - 判定 / Criteria：wire 逐字节等于 `0x94` + 四个位置值（nil 为 `0xc0`）；
///   sync/async 解码输出等于样本。
///   / Wire equals `0x94` plus four positional values (`0xc0` for nil); sync/async
///   outputs equal the samples.
#[test]
fn array_layout_option_null_holes_() {
    let config = policy_config_with_option_(
        MpStructLayout::Array,
        OrderPolicy::Fixed,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
        OptionRepr::Null,
    );
    let samples = [
        HoleMessage {
            head_: 5u64,
            first_: None,
            second_: None,
            tail_: 7u64,
        },
        HoleMessage {
            head_: 5u64,
            first_: Some(2u64),
            second_: None,
            tail_: 7u64,
        },
        HoleMessage {
            head_: 5u64,
            first_: None,
            second_: Some(3u64),
            tail_: 7u64,
        },
        HoleMessage {
            head_: 5u64,
            first_: Some(2u64),
            second_: Some(3u64),
            tail_: 7u64,
        },
    ];
    for sample in samples {
        let expected = wire_hole_(sample.head_, sample.first_, sample.second_, sample.tail_);
        let mut generator = HoleGen::new_(&sample);
        let wire = encode_sync_generic_(&mut generator, &config).expect("位置洞编码不应失败");
        assert_eq!(wire, expected);
        assert_eq!(wire[0], 0x94u8);
        let decoded = decode_sync_generic_(HoleParser::new_(), &wire, &config)
            .expect("位置洞 sync 解码不应失败");
        assert_eq!(decoded, sample);
        let async_decoded = decode_async_generic_output_(HoleParser::new_(), &wire, &config)
            .expect("位置洞 async 解码不应失败");
        assert_eq!(async_decoded, sample);
    }
}

// -- MapName + OrderPolicy::Fixed 违规 --------------------------------------

/// MapName 布局下字段顺序颠倒的 wire（title 在 id 之前）。
fn wire_title_before_id_map_name_() -> Vec<u8> {
    let mut bytes = vec![0x84u8];
    bytes.extend(str_bytes_("title"));
    bytes.extend(str_bytes_("hi"));
    bytes.extend(str_bytes_("id"));
    bytes.extend(u64_bytes_(1u64));
    bytes.extend(str_bytes_("tags"));
    bytes.push(0x92u8);
    bytes.extend(str_bytes_("a"));
    bytes.extend(str_bytes_("b"));
    bytes.extend(str_bytes_("kind"));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[0], KIND_TAG_WIDTH));
    bytes.push(0xc0u8);
    bytes
}

/// 验证 MapName 布局 + `OrderPolicy::Fixed` 的字段顺序违规与偏移。
/// Verify the MapName + `OrderPolicy::Fixed` order violation and offset.
///
/// - 目标 / Goal：MapName 布局中 `title` 在 `id` 之前时 parser 报
///   `OrderViolation`，绝对偏移为 `id` key（名+值前）结束处；同一 wire 在
///   `order=Any` 下成功。
///   / Under MapName, `title` before `id` reports `OrderViolation` with the offset
///   at the end of the `id` key; the same wire decodes with `order=Any`.
/// - 手段 / Method：wire 为 `{"title":"hi","id":1,...}` 的 MapName 编码，分别用
///   Fixed / Any 配置 1 字节 sync 解码。
///   / Decode the MapName wire with Fixed / Any through 1-byte sync windows.
/// - 判定 / Criteria：Fixed 下为 `Message(OrderViolation)` 且 `sum() == 13`
///   （map 头 1 + title 名 6 + title 值 3 + id 名 3）；Any 下等于样本。
///   / Fixed yields `Message(OrderViolation)` with `sum() == 13`; Any decodes to
///   the sample.
#[test]
fn order_fixed_violation_map_name_() {
    let wire = wire_title_before_id_map_name_();
    let fixed_config = policy_config_with_option_(
        MpStructLayout::MapName,
        OrderPolicy::Fixed,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    match decode_sync_bytes_(&wire, &fixed_config) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Message(TrMessageError::OrderViolation)
            );
            assert_eq!(error.sum(), 13usize);
        }
        other => panic!("期望 OrderViolation，实际 {other:?}"),
    }
    let any_config = policy_config_with_option_(
        MpStructLayout::MapName,
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    let decoded = decode_sync_bytes_(&wire, &any_config).expect("order=Any 解码不应失败");
    assert_eq!(decoded, sample_unit_());
}

// -- DuplicatePolicy::Last 对容器字段 --------------------------------------

/// `tags` 重复出现的 wire（第二个值是 `["c"]`）。
fn wire_duplicate_tags_() -> Vec<u8> {
    let mut bytes = vec![0x85u8];
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(1u64));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[1], MESSAGE_TAG_WIDTH));
    bytes.extend(str_bytes_("hi"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(str_bytes_("a"));
    bytes.extend(str_bytes_("b"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[3], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[0], KIND_TAG_WIDTH));
    bytes.push(0xc0u8);
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.push(0x91u8);
    bytes.extend(str_bytes_("c"));
    bytes
}

/// 验证 `DuplicatePolicy::Last` 对容器字段（`Vec<String>`）整体替换。
/// Verify `DuplicatePolicy::Last` replaces a container field (`Vec<String>`).
///
/// - 目标 / Goal：重复的 `tags` key 第二次出现时，`Last` 策略清空旧容器并以新
///   容器整体替换。
///   / When the duplicated `tags` key appears again, `Last` clears the old
///   container and replaces it with the new one.
/// - 手段 / Method：wire 为 `tags:["a","b"]` 后再次 `tags:["c"]`，用
///   `duplicate=Last` 做 1 字节 sync 解码。
///   / Decode a wire with `tags:["a","b"]` followed by `tags:["c"]` using
///   `duplicate=Last`.
/// - 判定 / Criteria：wire 首字节为 `0x85`（5 entry）；输出 `tags == ["c"]`，
///   其余字段等于原样本。
///   / Wire starts with `0x85` (5 entries); output `tags == ["c"]` and the other
///   fields equal the original sample.
#[test]
fn duplicate_last_container_() {
    let config = policy_config_with_option_(
        MpStructLayout::MapTag,
        OrderPolicy::Any,
        UnknownPolicy::Error,
        DuplicatePolicy::Last,
        OptionRepr::Absent,
    );
    let wire = wire_duplicate_tags_();
    assert_eq!(wire[0], 0x85u8);
    let decoded = decode_sync_bytes_(&wire, &config).expect("容器字段 Last 解码不应失败");
    let mut expected = sample_unit_();
    expected.tags_ = vec![AbsString::from("c")];
    assert_eq!(decoded, expected);
    assert_eq!(decoded.tags_.len(), 1usize);
}

// -- 异步错误路径 ------------------------------------------------------------

/// 验证未知字段/未知 variant 在真实异步驱动下的错误类别与偏移与同步一致。
/// Verify unknown-field/unknown-variant errors match sync under real async.
///
/// - 目标 / Goal：同一错误 wire 经 1 字节 demand 的异步驱动时，错误类别与
///   `read`/`sum` 与同步驱动完全一致。
///   / The same error wire through the 1-byte async driver yields the same error
///   kind and `read`/`sum` as the sync driver.
/// - 手段 / Method：分别构造未知字段（MapTag）与未知 variant 的 wire，先取同步
///   错误，再取异步结构化错误并比较。
///   / Build unknown-field (MapTag) and unknown-variant wires, take the sync
///   error, then the async structured error, and compare.
/// - 判定 / Criteria：两种驱动的 `kind()`/`read()`/`sum()` 全相等。
///   / `kind()`, `read()` and `sum()` are equal between the two drivers.
#[test]
fn async_error_matches_sync_() {
    let config = map_tag_config_();
    let unknown_tag = unknown_message_tag_();
    let mut unknown_field_wire = vec![0x84u8];
    unknown_field_wire.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    unknown_field_wire.extend(u64_bytes_(1u64));
    unknown_field_wire.extend(tag_bytes_(unknown_tag, MESSAGE_TAG_WIDTH));
    let unknown_variant_wire = {
        let mut wire = prefix_until_kind_union_();
        wire.extend(tag_bytes_(KIND_TAGS[1] + 1u32, KIND_TAG_WIDTH));
        wire
    };

    for wire in [unknown_field_wire, unknown_variant_wire] {
        let sync_error = match decode_sync_bytes_(&wire, &config) {
            Err(DecodeFailure::Machine(error)) => error,
            other => panic!("同步解码应失败，实际 {other:?}"),
        };
        let async_error = match decode_async_error_(MessageParser::new_(&config), &wire, &config) {
            AsyncDecodeFailure::Machine(error) => error,
            other => panic!("异步解码应失败，实际 {other:?}"),
        };
        assert_eq!(async_error.kind(), sync_error.kind());
        assert_eq!(async_error.read(), sync_error.read());
        assert_eq!(async_error.sum(), sync_error.sum());
    }
}

// -- SkipValue 边界 ----------------------------------------------------------

/// 构造第 `index` 个不在 schema 里的 u16 字段 tag。
fn nth_unknown_message_tag_(index: usize) -> u32 {
    (0u32..=0xffffu32)
        .filter(|tag| !MESSAGE_TAGS.contains(tag))
        .nth(index)
        .expect("u16 值域内存在足够未知 tag")
}

/// 未知字段值为「负数 fixint / float64 / fixext2 / ext8」的 wire。
fn wire_skip_numbers_ext_() -> Vec<u8> {
    let unknown_a = nth_unknown_message_tag_(0usize);
    let unknown_b = nth_unknown_message_tag_(1usize);
    let unknown_c = nth_unknown_message_tag_(2usize);
    let unknown_d = nth_unknown_message_tag_(3usize);
    let mut bytes = vec![0x88u8];
    bytes.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(1u64));
    // -1（negative fixint）。
    bytes.extend(tag_bytes_(unknown_a, MESSAGE_TAG_WIDTH));
    bytes.push(0xffu8);
    // float64 1500.0（0xcb + 8B 大端）。
    bytes.extend(tag_bytes_(unknown_b, MESSAGE_TAG_WIDTH));
    bytes.push(0xcbu8);
    bytes.extend_from_slice(&1500.0f64.to_be_bytes());
    // fixext2（0xd5 + type + 2B payload）。
    bytes.extend(tag_bytes_(unknown_c, MESSAGE_TAG_WIDTH));
    bytes.push(0xd5u8);
    bytes.push(0x7fu8);
    bytes.extend_from_slice(&[0xaa, 0xbb]);
    // ext8（0xc7 + len(2) + type + 2B payload）。
    bytes.extend(tag_bytes_(unknown_d, MESSAGE_TAG_WIDTH));
    bytes.push(0xc7u8);
    bytes.push(0x02u8);
    bytes.push(0x01u8);
    bytes.extend_from_slice(&[0x11, 0x22]);
    bytes.extend(tag_bytes_(MESSAGE_TAGS[1], MESSAGE_TAG_WIDTH));
    bytes.extend(str_bytes_("hi"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[2], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(str_bytes_("a"));
    bytes.extend(str_bytes_("b"));
    bytes.extend(tag_bytes_(MESSAGE_TAGS[3], MESSAGE_TAG_WIDTH));
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_(KIND_TAGS[0], KIND_TAG_WIDTH));
    bytes.push(0xc0u8);
    bytes
}

/// 验证 SkipValue 对数字（负数/fixint、float64）与 ext/fixext 的跳过。
/// Verify SkipValue for numbers (negative/fixint, float64) and ext/fixext.
///
/// - 目标 / Goal：未知字段值是负数 fixint、float64、fixext2、ext8 时，token 层
///   恰好跳过完整值并继续解析后续已知字段。
///   / Unknown values that are a negative fixint, float64, fixext2 and ext8 are
///   each skipped completely and known fields afterwards still decode.
/// - 手段 / Method：在 id 与 title 之间插入 4 个未知字段（上述值），用
///   `unknown=Skip` 配置做 1 字节 sync 解码。
///   / Insert four unknown fields (the values above) between id and title and
///   decode with `unknown=Skip` through a 1-byte sync window.
/// - 判定 / Criteria：解码输出等于 4 字段样本（未知字段不落槽）。
///   / The decoded output equals the 4-field sample (unknowns leave no slot).
#[test]
fn unknown_field_skip_number_ext_() {
    let config = policy_config_with_option_(
        MpStructLayout::MapTag,
        OrderPolicy::Any,
        UnknownPolicy::Skip,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    let wire = wire_skip_numbers_ext_();
    let decoded = decode_sync_bytes_(&wire, &config).expect("数字/ext 跳过解码不应失败");
    assert_eq!(decoded, sample_unit_());
}

/// 验证 SkipValue 遇非法 tag（`0xc1`）时的 `Token(InvalidTag)` 偏移。
/// Verify the `Token(InvalidTag)` offset when SkipValue meets tag `0xc1`.
///
/// - 目标 / Goal：未知字段值为非法 tag `0xc1` 时，跳过状态机在非法字节处报
///   `Token(InvalidTag)`，绝对偏移指向该非法字节（而非其后）。
///   / A `0xc1` tag in the unknown value reports `Token(InvalidTag)` at the
///   illegal byte (not after it).
/// - 手段 / Method：wire 为 `0x85` map 头 + id + 未知 key tag + `0xc1`，用
///   `unknown=Skip` 做 1 字节 sync 解码。
///   / Decode a wire `0x85` map header + id + unknown key tag + `0xc1` with
///   `unknown=Skip`.
/// - 判定 / Criteria：错误种类为 `Token(InvalidTag)`，`sum() == 8`
///   （map 头 1 + id key 3 + id 值 1 + 未知 key 3）。
///   / The kind is `Token(InvalidTag)` and `sum() == 8`.
#[test]
fn unknown_field_skip_invalid_tag_() {
    let config = policy_config_with_option_(
        MpStructLayout::MapTag,
        OrderPolicy::Any,
        UnknownPolicy::Skip,
        DuplicatePolicy::Error,
        OptionRepr::Absent,
    );
    let unknown_tag = nth_unknown_message_tag_(0usize);
    let mut wire = vec![0x85u8];
    wire.extend(tag_bytes_(MESSAGE_TAGS[0], MESSAGE_TAG_WIDTH));
    wire.extend(u64_bytes_(1u64));
    wire.extend(tag_bytes_(unknown_tag, MESSAGE_TAG_WIDTH));
    wire.push(0xc1u8);
    match decode_sync_bytes_(&wire, &config) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag)
            );
            assert_eq!(error.sum(), 8usize);
        }
        other => panic!("期望 InvalidTag，实际 {other:?}"),
    }
}

// == 用户入口 wrapper（模拟 derive 输出） ======================================

impl Message {
    /// 模拟 derive 输出：构造解码器（生成物类型在测试模块内私有）。
    fn denco_decoder(config: &MessageConfig) -> impl TrMessageDecoder<Output = Self> {
        MessageParser::new_(&MpFormatConfig::new(MpStructLayout::MapTag, *config))
    }

    /// 模拟 derive 输出：构造编码器。
    fn denco_encoder(&self, _config: &MessageConfig) -> impl TrMessageEncoder<'_, Value = Self> {
        MessageGen::new_(self)
    }
}

/// 用用户入口 wrapper（`TrDecoder`）做 1 字节同步解码。
fn decode_sync_wrapper_<T, D>(mut decoder: D, bytes: &[u8]) -> Result<T, DecodeFailure>
where
    D: TrDecoder<T, Output = T, Error = MpMessageDecodeError>,
{
    let mut consumed = 0usize;
    let outcome: Result<(), DecodeFailure> = {
        let mut machine = decoder.machine();
        let mut reader = BufReader::with_capacity(1usize, bytes);
        loop {
            let window = reader.fill_buf().map_err(DecodeFailure::Io)?;
            if window.is_empty() {
                break Err(DecodeFailure::Machine(MpMessageDecodeError::new(
                    MpMessageDecodeKind::Token(MpDecodeKind::UnexpectedEof),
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
    D: TrDecoder<T, Output = T, Error = MpMessageDecodeError>,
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
    D: TrDecoder<T, Output = T, Error = MpMessageDecodeError>,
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

/// 验证 derive 用户入口（`MpDecoder`）的 1 字节 sync/async 解码。
/// Verify the derive user entry (`MpDecoder`) through 1-byte sync/async decode.
///
/// - 目标 / Goal：模拟 derive 的 inherent 方法返回 `impl TrMessageDecoder<Output =
///   Message>`，交给 `MpDecoder` 后由 blanket `TrDecoder<Message>` 驱动；用户不
///   需要命名生成物，也不需要 `TrDecoder<Message>` turbofish。
///   / The simulated derive inherent method returns
///   `impl TrMessageDecoder<Output = Message>`; `MpDecoder` provides a blanket
///   `TrDecoder<Message>`; users name neither the generated type nor the
///   `TrDecoder<Message>` turbofish.
/// - 手段 / Method：用 `MpDecoder::new(Message::denco_decoder(...), config)` 分别跑
///   1 字节 sync 与真实 async 解码。
///   / Decode through `MpDecoder::new(Message::denco_decoder(...), config)` with
///   1-byte sync and real async drivers.
/// - 判定 / Criteria：两种驱动都解出 `sample_unit_()`。
///   / Both drivers decode to `sample_unit_()`.
#[test]
fn user_entry_decode_roundtrip_() {
    let config = map_tag_config_();
    let wire = wire_unit_();

    let decoder = MpDecoder::new(Message::denco_decoder(&config.message), config);
    let decoded: Message = decode_sync_wrapper_(decoder, &wire).expect("wrapper sync 解码不应失败");
    assert_eq!(decoded, sample_unit_());

    let decoder = MpDecoder::new(Message::denco_decoder(&config.message), config);
    let async_decoded: Message =
        decode_async_wrapper_(decoder, &wire).expect("wrapper async 解码不应失败");
    assert_eq!(async_decoded, sample_unit_());
}

/// 验证 derive 用户入口（`MpEncoder`）的编码与 raw 机器逐字节一致。
/// Verify the derive user entry (`MpEncoder`) produces the same bytes as the raw
/// machine.
///
/// - 目标 / Goal：模拟 derive 的 `denco_encoder` 返回 `impl TrMessageEncoder<'_>`，
///   交给 `MpEncoder` 后编码结果与 raw `MpMessageEncoder` 路径完全一致；编码侧在
///   driver 调用点给一次 `T = Message` 锚点。
///   / The simulated derive `denco_encoder` returns
///   `impl TrMessageEncoder<'_>`; `MpEncoder` output equals the raw machine path;
///   the encode driver takes a single `T = Message` anchor.
/// - 手段 / Method：对同一 `sample_unit_()` 分别走 raw 编码与 wrapper 编码
///   （1 字节 sync + 真实 async），逐字节比较。
///   / Encode `sample_unit_()` through the raw and wrapper paths (1-byte sync and
///   real async) and compare bytes.
/// - 判定 / Criteria：wrapper sync/async 字节都等于 raw 编码字节。
///   / Wrapper sync/async bytes both equal the raw encoding bytes.
#[test]
fn user_entry_encode_matches_raw_() {
    let config = map_tag_config_();
    let sample = sample_unit_();
    let raw_sync = encode_sync_bytes_(&sample, &config).expect("raw 同步编码不应失败");
    let raw_async = encode_async_bytes_(&sample, &config).expect("raw 异步编码不应失败");

    let encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
    let wrapper_sync =
        encode_sync_wrapper_::<Message, _>(encoder).expect("wrapper 同步编码不应失败");
    assert_eq!(wrapper_sync, raw_sync);

    let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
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

/// `ContainerInner` 的 parser。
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

    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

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
            (ContainerInnerDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Tag(tag))) => {
                match tag {
                    0u32 => {
                        self.state_ = ContainerInnerDecodeState::CodeValue;
                        Ok(DecodeAction::NeedValue {
                            kind: TokenKind::U64,
                        })
                    }
                    1u32 => {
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

    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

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
            (ContainerMsgDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Tag(tag))) => {
                match tag {
                    0u32 => {
                        self.state_ = ContainerMsgDecodeState::IdValue;
                        Ok(DecodeAction::NeedValue {
                            kind: TokenKind::U64,
                        })
                    }
                    1u32 => {
                        self.state_ = ContainerMsgDecodeState::InnerOrNull;
                        Ok(DecodeAction::NeedStructBeginOrNull {
                            key_width: Self::TAG_WIDTH,
                        })
                    }
                    2u32 => {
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
    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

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

/// `ContainerMsg` 的 generator：None 时按 `null_repr_` 写 nil 或省略字段。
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
    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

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

/// 容器 Option 样本的期望 wire（MapTag 布局）。
fn wire_container_msg_(
    null_repr: bool,
    id: u64,
    inner: Option<(&u64, &str)>,
    nums: Option<&[u64]>,
) -> Vec<u8> {
    let count = 1usize
        + usize::from(inner.is_some() || null_repr)
        + usize::from(nums.is_some() || null_repr);
    let mut bytes = vec![0x80u8 | count as u8];
    bytes.extend(tag_bytes_(0u32, MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(id));
    if inner.is_some() || null_repr {
        bytes.extend(tag_bytes_(1u32, MESSAGE_TAG_WIDTH));
        match inner {
            Some((code, label)) => {
                bytes.push(0x82u8);
                bytes.extend(tag_bytes_(0u32, MESSAGE_TAG_WIDTH));
                bytes.extend(u64_bytes_(*code));
                bytes.extend(tag_bytes_(1u32, MESSAGE_TAG_WIDTH));
                bytes.extend(str_bytes_(label));
            }
            None => bytes.push(0xc0u8),
        }
    }
    if nums.is_some() || null_repr {
        bytes.extend(tag_bytes_(2u32, MESSAGE_TAG_WIDTH));
        match nums {
            Some(nums) => {
                bytes.push(0x90u8 | nums.len() as u8);
                for value in nums {
                    bytes.extend(u64_bytes_(*value));
                }
            }
            None => bytes.push(0xc0u8),
        }
    }
    bytes
}

/// 验证容器型 Option 的显式 null 析取（MP 产品机）。
/// Verify the explicit-null disjunction for container `Option`s (MP machine).
///
/// - 目标 / Goal：`Option<Inner>` / `Option<Vec<u64>>` 为 `None` 时用
///   `NeedStructBeginOrNull`/`NeedSeqBeginOrNull` 消费 nil 并收到
///   `TokenEvent::Null`；`Some` 时走正常 map/array 头。
///   / `None` uses the OrNull actions to consume nil and deliver
///   `TokenEvent::Null`; `Some` takes the normal map/array header path.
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
    let config = policy_config_with_option_(
        MpStructLayout::MapTag,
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
            wire_container_msg_(true, 1u64, Some((&2u64, "x")), Some(&[1u64, 2u64])),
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
    let config = policy_config_with_option_(
        MpStructLayout::MapTag,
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
    let some_wire = wire_container_msg_(false, 1u64, Some((&2u64, "x")), Some(&[1u64, 2u64]));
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

    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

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
            (OptElemsDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Tag(tag))) => match tag {
                0u32 => {
                    self.state_ = OptElemsDecodeState::IdValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
                1u32 => {
                    self.state_ = OptElemsDecodeState::NumsBegin;
                    Ok(DecodeAction::NeedSeqBegin)
                }
                2u32 => {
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

/// `OptElems` 的 generator：`None` 元素写 nil。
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
    const TAG_WIDTH: TagWidth = MESSAGE_TAG_WIDTH;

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

/// 元素位置 Option 样本的期望 wire（MapTag 布局）。
fn wire_opt_elems_(id: u64, nums: &[Option<u64>], names: &[Option<&str>]) -> Vec<u8> {
    let mut bytes = vec![0x83u8];
    bytes.extend(tag_bytes_(0u32, MESSAGE_TAG_WIDTH));
    bytes.extend(u64_bytes_(id));
    bytes.extend(tag_bytes_(1u32, MESSAGE_TAG_WIDTH));
    bytes.push(0x90u8 | nums.len() as u8);
    for value in nums {
        match value {
            Some(inner) => bytes.extend(u64_bytes_(*inner)),
            None => bytes.push(0xc0u8),
        }
    }
    bytes.extend(tag_bytes_(2u32, MESSAGE_TAG_WIDTH));
    bytes.push(0x90u8 | names.len() as u8);
    for value in names {
        match value {
            Some(inner) => bytes.extend(str_bytes_(inner)),
            None => bytes.push(0xc0u8),
        }
    }
    bytes
}

/// 验证 `Vec<Option<u64>>` / `Vec<Option<String>>` 的 1 字节 sync/async 往返。
/// Verify `Vec<Option<u64>>` / `Vec<Option<String>>` through 1-byte sync/async.
///
/// - 目标 / Goal：元素状态用 `NeedElemOrEnd { allow_null: true }`，`Some` 解为
///   正常值、null 解为 `None`；编码侧 `None` 用
///   `WriteValue { kind: T, value: Null }` 写 nil。
///   / Element state uses `NeedElemOrEnd { allow_null: true }`: `Some` decodes to a
///   value and null to `None`; encoding writes nil via
///   `WriteValue { kind: T, value: Null }` for `None`.
/// - 手段 / Method：混合样本 `[Some(1),None,Some(3)]` / `[None,Some("a")]` 与空
///   Vec 样本，1 字节 sync + 真实 async 往返，并与手写 wire 比较。
///   / Round-trip mixed samples `[Some(1),None,Some(3)]` / `[None,Some("a")]` and
///   empty Vecs with 1-byte sync/async, compared against hand-written wire.
/// - 判定 / Criteria：编码字节逐字节等于手写 wire（null 为 `0xc0`）；sync/async
///   解码等于样本。
///   / Encoded bytes equal the wire (`0xc0` for null); sync/async decode equals
///   the samples.
#[test]
fn vec_option_elements_roundtrip_() {
    let config = map_tag_config_();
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

/// 验证全 null 元素数组的 1 字节 sync/async 往返。
/// Verify an all-null element array through 1-byte sync/async.
///
/// - 目标 / Goal：`nums = [None, None]` 编码为 `92 c0 c0`，解码回两个 `None`。
///   / `nums = [None, None]` encodes to `92 c0 c0` and decodes back to two
///   `None`s.
/// - 手段 / Method：固定样本，1 字节 sync 编码/解码 + 真实 async 解码。
///   / Fixed sample with 1-byte sync encode/decode plus real async decode.
/// - 判定 / Criteria：wire 逐字节相等；解码等于样本。
///   / Wire is byte-exact and decoded output equals the sample.
#[test]
fn vec_option_all_null_() {
    let config = map_tag_config_();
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
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 自由 map：NeedMapBegin / NeedEntryOrEnd / MapBegin / MapEnd / WriteMap* / WriteEntry*
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 任意 `u64` 的 MP 最小表示（测试用：positive fixint / uint8/16/32/64）。
fn u64_minimal_bytes_(value: u64) -> Vec<u8> {
    if value <= 0x7fu64 {
        vec![value as u8]
    } else if value <= u64::from(u8::MAX) {
        vec![0xccu8, value as u8]
    } else if value <= u64::from(u16::MAX) {
        let bytes = (value as u16).to_be_bytes();
        vec![0xcdu8, bytes[0], bytes[1]]
    } else if value <= u64::from(u32::MAX) {
        let bytes = (value as u32).to_be_bytes();
        vec![0xceu8, bytes[0], bytes[1], bytes[2], bytes[3]]
    } else {
        let bytes = value.to_be_bytes();
        vec![
            0xcfu8, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]
    }
}

/// 手写 `Map<u64, u64>` wire：fixmap 头 + 每个 entry 的 key/value 最小表示。
fn wire_map_u64_u64_(entries: &[(u64, u64)]) -> Vec<u8> {
    let mut bytes = vec![0x80u8 | entries.len() as u8];
    for (key, value) in entries {
        bytes.extend_from_slice(&u64_minimal_bytes_(*key));
        bytes.extend_from_slice(&u64_minimal_bytes_(*value));
    }
    bytes
}

/// `Map<u64, u64>` 解码 parser：交替读 key/value，验证 `NeedEntryOrEnd` 与
/// `MapEnd` 的计数推进。
#[derive(Debug)]
struct MapU64U64Parser {
    count_: usize,
    key_: Option<u64>,
    entries_: Vec<(u64, u64)>,
    output_: Option<Vec<(u64, u64)>>,
}

impl MapU64U64Parser {
    fn new_() -> Self {
        MapU64U64Parser {
            count_: 0usize,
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
                self.count_ = count.ok_or(TrMessageError::UnexpectedToken)?;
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
                if self.count_ != self.entries_.len() {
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
    count_: usize,
    key_: Option<AbsString<Global>>,
    entries_: Vec<(AbsString<Global>, u64)>,
    output_: Option<Vec<(AbsString<Global>, u64)>>,
}

impl MapStrU64Parser {
    fn new_() -> Self {
        MapStrU64Parser {
            count_: 0usize,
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
                self.count_ = count.ok_or(TrMessageError::UnexpectedToken)?;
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
                if self.count_ != self.entries_.len() {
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
    count_: usize,
    map_count_: usize,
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
            count_: 0usize,
            map_count_: 0usize,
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
                self.map_count_ = count.ok_or(TrMessageError::UnexpectedToken)?;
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
                self.count_ = count.ok_or(TrMessageError::UnexpectedToken)?;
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
                if self.count_ != self.bucket_.len() {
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
                if self.map_count_ != self.entries_.len() {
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
    inner_count_: usize,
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
            inner_count_: 0usize,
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
            (NestedMapPhase::Start, TokenEvent::MapBegin { count }) => {
                if count.is_none() {
                    return Err(TrMessageError::UnexpectedToken);
                }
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
                self.inner_count_ = count.ok_or(TrMessageError::UnexpectedToken)?;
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
                if self.inner_count_ != self.inner_.len() {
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

/// 含一个自由 map 字段的 struct 解码 parser（布局无关：只看语义事件）。
#[derive(Debug)]
struct StructMapParser {
    phase_: StructMapPhase,
    map_count_: usize,
    key_: Option<u64>,
    entries_: Vec<(u64, u64)>,
    output_: Option<Vec<(u64, u64)>>,
}

/// 含 map 字段 struct 的解码阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StructMapPhase {
    Start,
    Fields,
    MapBeginWait,
    MapKey,
    MapValue,
    Done,
}

impl StructMapParser {
    fn new_() -> Self {
        StructMapParser {
            phase_: StructMapPhase::Start,
            map_count_: 0usize,
            key_: None,
            entries_: Vec::new(),
            output_: None,
        }
    }
}

impl TrMessageDecoder for StructMapParser {
    type Output = Vec<(u64, u64)>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.phase_, event) {
            (StructMapPhase::Start, TokenEvent::StructBegin { count }) => {
                if let Some(count) = count
                    && count != 1usize
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.phase_ = StructMapPhase::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (StructMapPhase::Fields, TokenEvent::FieldKey(_)) => {
                self.phase_ = StructMapPhase::MapBeginWait;
                Ok(DecodeAction::NeedMapBegin)
            }
            (StructMapPhase::MapBeginWait, TokenEvent::MapBegin { count }) => {
                self.map_count_ = count.ok_or(TrMessageError::UnexpectedToken)?;
                self.phase_ = StructMapPhase::MapKey;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            (
                StructMapPhase::MapKey,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(key),
                },
            ) => {
                self.key_ = Some(key);
                self.phase_ = StructMapPhase::MapValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (
                StructMapPhase::MapValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                let key = self.key_.take().ok_or(TrMessageError::UnexpectedToken)?;
                self.entries_.push((key, value));
                self.phase_ = StructMapPhase::MapKey;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            (StructMapPhase::MapKey, TokenEvent::MapEnd) => {
                if self.map_count_ != self.entries_.len() {
                    return Err(TrMessageError::CountMismatch);
                }
                self.phase_ = StructMapPhase::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (StructMapPhase::Fields, TokenEvent::StructEnd) => {
                self.output_ = Some(core::mem::take(&mut self.entries_));
                self.phase_ = StructMapPhase::Done;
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

/// 含一个自由 map 字段的 struct 编码 generator：`WriteFieldBegin` + map 动作 +
/// `WriteFieldEnd`，struct 头按配置的 layout 写出。
struct StructMapGen<'v> {
    field_: FieldRef,
    entries_: &'v [(u64, u64)],
    index_: usize,
    state_: StructMapGenState,
}

/// 含 map 字段 struct 的编码阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StructMapGenState {
    StructBegin,
    FieldBegin,
    MapBegin,
    Entry,
    MapEnd,
    FieldEnd,
    StructEnd,
    Done,
}

impl<'v> StructMapGen<'v> {
    fn new_(field: FieldRef, entries: &'v [(u64, u64)]) -> Self {
        StructMapGen {
            field_: field,
            entries_: entries,
            index_: 0usize,
            state_: StructMapGenState::StructBegin,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for StructMapGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            StructMapGenState::StructBegin => EncodeAction::WriteStructBegin {
                count: 1usize,
                key_width: Self::TAG_WIDTH,
            },
            StructMapGenState::FieldBegin => EncodeAction::WriteFieldBegin {
                field: self.field_,
                key_width: Self::TAG_WIDTH,
            },
            StructMapGenState::MapBegin => EncodeAction::WriteMapBegin {
                count: self.entries_.len(),
            },
            StructMapGenState::Entry => {
                let (key, value) = self.entries_[self.index_];
                EncodeAction::WriteEntry {
                    key_kind: TokenKind::U64,
                    key: EncodeValue::U64(key),
                    value_kind: TokenKind::U64,
                    value: EncodeValue::U64(value),
                }
            }
            StructMapGenState::MapEnd => EncodeAction::WriteMapEnd,
            StructMapGenState::FieldEnd => EncodeAction::WriteFieldEnd,
            StructMapGenState::StructEnd => EncodeAction::WriteStructEnd,
            StructMapGenState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (StructMapGenState::StructBegin, EncodeAck::StructBegin) => {
                self.state_ = StructMapGenState::FieldBegin;
            }
            (StructMapGenState::FieldBegin, EncodeAck::FieldBegin) => {
                self.state_ = StructMapGenState::MapBegin;
            }
            (StructMapGenState::MapBegin, EncodeAck::MapBegin) => {
                self.index_ = 0usize;
                self.state_ = if self.entries_.is_empty() {
                    StructMapGenState::MapEnd
                } else {
                    StructMapGenState::Entry
                };
            }
            (StructMapGenState::Entry, EncodeAck::Entry) => {
                self.index_ += 1usize;
                if self.index_ >= self.entries_.len() {
                    self.state_ = StructMapGenState::MapEnd;
                }
            }
            (StructMapGenState::MapEnd, EncodeAck::MapEnd) => {
                self.state_ = StructMapGenState::FieldEnd;
            }
            (StructMapGenState::FieldEnd, EncodeAck::FieldEnd) => {
                self.state_ = StructMapGenState::StructEnd;
            }
            (StructMapGenState::StructEnd, EncodeAck::StructEnd) => {
                self.state_ = StructMapGenState::Done;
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

/// 只发出一个「不支持的 key kind」`WriteEntry` 的 generator（错误路径测试用）。
struct UnsupportedKeyGen {
    state_: u8,
}

impl UnsupportedKeyGen {
    fn new_() -> Self {
        UnsupportedKeyGen { state_: 0u8 }
    }
}

impl<'v> TrMessageEncoder<'v> for UnsupportedKeyGen {
    type Value = ();
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            0u8 => EncodeAction::WriteMapBegin { count: 1usize },
            1u8 => EncodeAction::WriteEntry {
                key_kind: TokenKind::Bool,
                key: EncodeValue::Bool(true),
                value_kind: TokenKind::U64,
                value: EncodeValue::U64(1u64),
            },
            _ => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if self.state_ == 0u8 && ack == EncodeAck::MapBegin {
            self.state_ = 1u8;
        }
    }
}

/// 验证 `Map<u64, u64>` 的 1 字节窗口往返与精确 wire。
/// Verify one-byte-window round-trip and exact wire for `Map<u64, u64>`.
///
/// - 目标 / Goal：leaf entry 用 `WriteEntry` 一次写出 key+value（MP 两个值），
///   解码按 `NeedMapBegin` → `NeedEntryOrEnd` 交替推进；多字节 value 跨 feed。
///   / Leaf entries are written by `WriteEntry` (key + value on MP wire) and
///   decoded through `NeedMapBegin` → `NeedEntryOrEnd`; multi-byte values cross
///   feeds.
/// - 手段 / Method：对 3 个 entry（含 uint16 value）同步编码并手写 wire 比较，
///   再用 1 字节输入窗口解码。
///   / Encode three entries (including a uint16 value), compare with hand-written
///   wire, then decode through a one-byte input window.
/// - 判定 / Criteria：编码字节逐字节相等；解码结果与输入样本相等。
///   / Encoded bytes match byte-for-byte and decoding yields the sample.
#[test]
fn map_u64_u64_roundtrip_and_wire_() {
    let entries: Vec<(u64, u64)> = vec![(1u64, 2u64), (3u64, 400u64), (5u64, 6u64)];
    let config = map_tag_config_();
    let mut generator = MapU64U64Gen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("map 编码不应失败");
    assert_eq!(bytes, wire_map_u64_u64_(&entries));
    let decoded: Vec<(u64, u64)> =
        decode_sync_generic_(MapU64U64Parser::new_(), &bytes, &config).expect("map 解码不应失败");
    assert_eq!(decoded, entries);
}

/// 验证空 map 的编码与解码。
/// Verify encoding and decoding of an empty map.
///
/// - 目标 / Goal：空 map 编码为 `0x80`；解码 `MapBegin{count:0}` 后立即
///   `MapEnd`，不读任何 key 字节。
///   / An empty map encodes as `0x80`; after `MapBegin{count:0}` the decoder
///   immediately emits `MapEnd` without reading key bytes.
/// - 手段 / Method：用空 entry 列表编码/解码。
///   / Encode and decode with an empty entry list.
/// - 判定 / Criteria：编码字节为 `[0x80]`；解码结果为空 `Vec`。
///   / The bytes are `[0x80]` and the decoded output is an empty `Vec`.
#[test]
fn map_empty_roundtrip_() {
    let entries: Vec<(u64, u64)> = Vec::new();
    let config = map_tag_config_();
    let mut generator = MapU64U64Gen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("空 map 编码不应失败");
    assert_eq!(bytes, vec![0x80u8]);
    let decoded: Vec<(u64, u64)> = decode_sync_generic_(MapU64U64Parser::new_(), &bytes, &config)
        .expect("空 map 解码不应失败");
    assert!(decoded.is_empty());
}

/// 验证 `Map<String, u64>`（String key）的往返与精确 wire。
/// Verify `Map<String, u64>` (string keys) round-trip and exact wire.
///
/// - 目标 / Goal：String key 用 MP str 写出，解码按 `NeedEntryOrEnd{key:
///   String}` 读回并借用/拷贝；value 是 u64。
///   / String keys are written as MP str and decoded through
///   `NeedEntryOrEnd{key: String}`; values are u64.
/// - 手段 / Method：两个 entry（"a"→1、"bb"→300）同步编码、手写 wire 比较、
///   1 字节窗口解码。
///   / Encode two entries ("a"→1, "bb"→300), compare with hand-written wire and
///   decode through a one-byte window.
/// - 判定 / Criteria：wire 为 `0x82 0xa1 'a' 0x01 0xa2 'b' 'b' 0xcd 0x01 0x2c`；
///   解码结果与输入相等。
///   / The wire is `0x82 0xa1 'a' 0x01 0xa2 'b' 'b' 0xcd 0x01 0x2c` and the
///   decoded output equals the input.
#[test]
fn map_str_u64_roundtrip_and_wire_() {
    let entries: Vec<(&str, u64)> = vec![("a", 1u64), ("bb", 300u64)];
    let config = map_tag_config_();
    let mut generator = MapStrU64Gen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("map 编码不应失败");
    let expected = vec![
        0x82u8, 0xa1u8, b'a', 0x01u8, 0xa2u8, b'b', b'b', 0xcdu8, 0x01u8, 0x2cu8,
    ];
    assert_eq!(bytes, expected);
    let decoded: Vec<(AbsString<Global>, u64)> =
        decode_sync_generic_(MapStrU64Parser::new_(), &bytes, &config).expect("map 解码不应失败");
    let expected_entries: Vec<(AbsString<Global>, u64)> = vec![
        (AbsString::from("a"), 1u64),
        (AbsString::from("bb"), 300u64),
    ];
    assert_eq!(decoded, expected_entries);
}

/// 验证 `Map<u64, Vec<u64>>`（容器 value）的往返。
/// Verify `Map<u64, Vec<u64>>` round-trip (container values).
///
/// - 目标 / Goal：容器 value 用 `WriteEntryBegin` + `WriteSeqBegin` +
///   `WriteValue` + `WriteSeqEnd` + `WriteEntryEnd` 写出；解码在 key 事件后走
///   `NeedSeqBegin`，SeqEnd 后回到 `NeedEntryOrEnd`。
///   / Container values use `WriteEntryBegin` + `WriteSeqBegin` + `WriteValue` +
///   `WriteSeqEnd` + `WriteEntryEnd`; decoding goes through `NeedSeqBegin` after
///   the key and returns to `NeedEntryOrEnd` after `SeqEnd`.
/// - 手段 / Method：两个 entry（含一个 2 元素 seq 与一个空 seq）同步编码、
///   1 字节窗口解码。
///   / Encode two entries (a 2-element seq and an empty seq) and decode through a
///   one-byte window.
/// - 判定 / Criteria：编码 wire 与手写字节相等；解码结果与输入相等。
///   / Encoded wire equals hand-written bytes and the decoded output equals the
///   input.
#[test]
fn map_u64_vec_roundtrip_and_wire_() {
    let entries: Vec<(u64, Vec<u64>)> = vec![(1u64, vec![2u64, 300u64]), (4u64, Vec::new())];
    let config = map_tag_config_();
    let mut generator = MapU64VecGen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("map 编码不应失败");
    let expected = vec![
        0x82u8, // fixmap(2)
        0x01u8, // key 1
        0x92u8, // fixarray(2)
        0x02u8, // 元素 2
        0xcdu8, 0x01u8, 0x2cu8, // 元素 300
        0x04u8, // key 4
        0x90u8, // 空 fixarray
    ];
    assert_eq!(bytes, expected);
    let decoded: Vec<(u64, Vec<u64>)> =
        decode_sync_generic_(MapU64VecParser::new_(), &bytes, &config).expect("map 解码不应失败");
    assert_eq!(decoded, entries);
}

/// 验证嵌套 map value 的往返与 wire。
/// Verify nested-map values round-trip and wire.
///
/// - 目标 / Goal：entry value 是另一个自由 map 时，`NeedMapBegin` 在 entry
///   value 位置工作，内层 `MapEnd` 后回到外层 `NeedEntryOrEnd`。
///   / When an entry value is another free map, `NeedMapBegin` works at the
///   entry-value position and the inner `MapEnd` returns to the outer
///   `NeedEntryOrEnd`.
/// - 手段 / Method：两个外层 entry（一个含 1 个内层 entry、一个空内层 map）
///   同步编码、手写 wire 比较、1 字节窗口解码。
///   / Encode two outer entries (one with a single inner entry, one with an empty
///   inner map), compare against hand-written wire and decode through a one-byte
///   window.
/// - 判定 / Criteria：wire 为 `0x82 0x01 0x81 0x02 0x03 0x04 0x80`；解码结果
///   与输入相等。
///   / The wire is `0x82 0x01 0x81 0x02 0x03 0x04 0x80` and the decoded output
///   equals the input.
#[test]
fn map_nested_value_roundtrip_and_wire_() {
    let entries: Vec<(u64, Vec<(u64, u64)>)> = vec![(1u64, vec![(2u64, 3u64)]), (4u64, Vec::new())];
    let config = map_tag_config_();
    let mut generator = NestedMapGen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("map 编码不应失败");
    assert_eq!(
        bytes,
        vec![0x82u8, 0x01u8, 0x81u8, 0x02u8, 0x03u8, 0x04u8, 0x80u8]
    );
    let decoded: Vec<(u64, Vec<(u64, u64)>)> =
        decode_sync_generic_(NestedMapParser::new_(), &bytes, &config).expect("map 解码不应失败");
    assert_eq!(decoded, entries);
}

/// 验证 map16 多字节头在 1 字节窗口下跨 feed。
/// Verify the multi-byte map16 header crosses feeds under a one-byte window.
///
/// - 目标 / Goal：16 个 entry 触发 `map16` 头（`0xde` + 2 字节长度）；
///   头状态必须跨 `feed` 保存，key/value 也必须逐个跨 feed。
///   / Sixteen entries trigger the `map16` header (`0xde` + 2-byte length); the
///   header state must survive across `feed` calls, as must every key/value.
/// - 手段 / Method：16 个 entry（key=i、value=100+i）同步编码并断言表头 3 字节，
///   再用 1 字节输入窗口解码。
///   / Encode 16 entries (key=i, value=100+i), assert the 3-byte header, then
///   decode through a one-byte input window.
/// - 判定 / Criteria：wire 前 3 字节为 `0xde 0x00 0x10`；解码结果与输入相等。
///   / The first three bytes are `0xde 0x00 0x10` and decoding yields the input.
#[test]
fn map16_header_cross_feed_roundtrip_() {
    let entries: Vec<(u64, u64)> = (0u64..16u64).map(|index| (index, 100u64 + index)).collect();
    let config = map_tag_config_();
    let mut generator = MapU64U64Gen::new_(&entries);
    let bytes = encode_sync_generic_(&mut generator, &config).expect("map16 编码不应失败");
    assert_eq!(&bytes[..3usize], &[0xdeu8, 0x00u8, 0x10u8]);
    assert_eq!(bytes.len(), 3usize + 32usize);
    let decoded: Vec<(u64, u64)> =
        decode_sync_generic_(MapU64U64Parser::new_(), &bytes, &config).expect("map16 解码不应失败");
    assert_eq!(decoded, entries);
}

/// 验证自由 map 不受 MP struct layout 影响。
/// Verify free maps are independent of the MP struct layout.
///
/// - 目标 / Goal：struct 头按 `MpStructLayout` 写（MapTag=map+tag、MapName=
///   map+str 名、Array=array+位置），而 struct 里的自由 map 字段永远是普通
///   MP map 头（`0x8*`）。
///   / The struct header follows `MpStructLayout` (MapTag=map+tag,
///   MapName=map+str name, Array=array+field positions), while the free-map
///   field inside always uses a plain MP map header (`0x8*`).
/// - 手段 / Method：同一 parser/generator 在三种 layout 下分别编码、手写 wire
///   比较并按同一 layout 解码。
///   / The same parser/generator encodes and decodes under all three layouts;
///   bytes are compared with hand-written wire.
/// - 判定 / Criteria：三种 layout 的编码字节分别等于预期（map 字段部分相同）；
///   解码结果都等于同一 map 数据。
///   / Encoded bytes equal the expectations for each layout (the map field part
///   is identical) and decoding yields the same map data.
#[test]
fn free_map_ignores_struct_layout_() {
    let entries: Vec<(u64, u64)> = vec![(1u64, 2u64), (3u64, 4u64)];
    let map_wire = wire_map_u64_u64_(&entries);
    let field = FieldRef {
        index: 0usize,
        name: "m",
        tag: resolve_tags_(TagWidth::U16, ["m"])[0],
    };

    let map_tag = map_tag_config_();
    let mut generator = StructMapGen::new_(field, &entries);
    let bytes = encode_sync_generic_(&mut generator, &map_tag).expect("MapTag 编码不应失败");
    let mut expected = vec![0x81u8];
    expected.extend_from_slice(&tag_bytes_(field.tag, TagWidth::U16));
    expected.extend_from_slice(&map_wire);
    assert_eq!(bytes, expected);
    let decoded: Vec<(u64, u64)> = decode_sync_generic_(StructMapParser::new_(), &bytes, &map_tag)
        .expect("MapTag 解码不应失败");
    assert_eq!(decoded, entries);

    let map_name = MpFormatConfig::map_name_default();
    let mut generator = StructMapGen::new_(field, &entries);
    let bytes = encode_sync_generic_(&mut generator, &map_name).expect("MapName 编码不应失败");
    let mut expected = vec![0x81u8];
    expected.extend_from_slice(&str_bytes_("m"));
    expected.extend_from_slice(&map_wire);
    assert_eq!(bytes, expected);
    let decoded: Vec<(u64, u64)> = decode_sync_generic_(StructMapParser::new_(), &bytes, &map_name)
        .expect("MapName 解码不应失败");
    assert_eq!(decoded, entries);

    let array = MpFormatConfig::array_default();
    let mut generator = StructMapGen::new_(field, &entries);
    let bytes = encode_sync_generic_(&mut generator, &array).expect("Array 编码不应失败");
    let mut expected = vec![0x91u8];
    expected.extend_from_slice(&map_wire);
    assert_eq!(bytes, expected);
    let decoded: Vec<(u64, u64)> =
        decode_sync_generic_(StructMapParser::new_(), &bytes, &array).expect("Array 解码不应失败");
    assert_eq!(decoded, entries);
}

/// 验证自由 map 的真实异步编解码与同步一致。
/// Verify real async free-map encode/decode matches the sync path.
///
/// - 目标 / Goal：同一产品机在 `abs_buff` 异步设备（1 字节 demand）下产出与
///   同步一致的字节和输出。
///   / The same product machine produces identical bytes and output on
///   `abs_buff` devices with a one-byte demand.
/// - 手段 / Method：先取同步编码字节，再用异步 generator 编码、异步 parser
///   解码。
///   / Take the sync bytes, then run async encode and async decode.
/// - 判定 / Criteria：异步编码字节 == 同步字节；异步解码输出 == 同步输出。
///   / Async encode bytes equal sync bytes and async decode output equals sync
///   output.
#[test]
fn async_map_matches_sync_() {
    let entries: Vec<(u64, u64)> = vec![(1u64, 2u64), (300u64, 400u64)];
    let config = map_tag_config_();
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

/// 验证不支持 key kind 的解码错误。
/// Verify the decode error for an unsupported key kind.
///
/// - 目标 / Goal：parser 在 `NeedEntryOrEnd{key: Bool}` 请求 bool key 时，
///   token 层在 entry 位置报 `UnsupportedMapKey`（尚未读 key 字节）。
///   / When the parser asks for a bool key via `NeedEntryOrEnd{key: Bool}`, the
///   token layer reports `UnsupportedMapKey` at the entry position (before
///   reading key bytes).
/// - 手段 / Method：用只请求 bool key 的 parser 解码 `[0x81]`（空 entry 的
///   fixmap(1) 头）。
///   / Decode `[0x81]` (fixmap(1)) with a parser that requests a bool key.
/// - 判定 / Criteria：错误种类为 `MpMessageDecodeKind::UnsupportedMapKey`；
///   `read() == 1`、`sum() == 1`（错误定位在 map 头之后）。
///   / The kind is `MpMessageDecodeKind::UnsupportedMapKey` with `read() == 1`
///   and `sum() == 1` (positioned right after the map header).
#[test]
fn error_unsupported_map_key_decode_() {
    let config = map_tag_config_();
    let bytes = vec![0x81u8];
    match decode_sync_generic_(UnsupportedKeyParser, &bytes, &config) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(error.kind(), MpMessageDecodeKind::UnsupportedMapKey);
            assert_eq!(error.read(), 1usize);
            assert_eq!(error.sum(), 1usize);
        }
        other => panic!("应报 UnsupportedMapKey，实际：{other:?}"),
    }
}

/// 验证不支持 key kind 的编码错误。
/// Verify the encode error for an unsupported key kind.
///
/// - 目标 / Goal：generator 用 `WriteEntry{key_kind: Bool, ...}` 写 bool key 时，
///   产品机在写出 key 之前报 `MpEncodeKind::UnsupportedMapKey`。
///   / When a generator writes a bool key via `WriteEntry{key_kind: Bool, ...}`,
///   the product machine reports `MpEncodeKind::UnsupportedMapKey` before writing
///   the key.
/// - 手段 / Method：用只发出该动作的 generator 编码。
///   / Encode with a generator that only emits that action.
/// - 判定 / Criteria：错误种类为 `MpEncodeKind::UnsupportedMapKey`，且
///   `written() == 1`（map 头 `0x81` 已写出，key 尚未写出）。
///   / The kind is `MpEncodeKind::UnsupportedMapKey` with `written() == 1` (the
///   `0x81` map header was written, the key was not).
#[test]
fn error_unsupported_map_key_encode_() {
    let config = map_tag_config_();
    let mut generator = UnsupportedKeyGen::new_();
    match encode_sync_generic_(&mut generator, &config) {
        Err(error) => {
            assert_eq!(error.kind(), MpEncodeKind::UnsupportedMapKey);
            assert_eq!(error.written(), 1usize);
        }
        Ok(bytes) => panic!("应报 UnsupportedMapKey，实际写出：{bytes:?}"),
    }
}

/// 验证 map key 的非法 MP tag 错误。
/// Verify the invalid-tag error for a map key.
///
/// - 目标 / Goal：key 位置读到非法 tag（`0xc1`）时，token 层报
///   `Token(InvalidTag)`，错误定位在 key 起点之后。
///   / An invalid tag (`0xc1`) at the key position yields `Token(InvalidTag)`
///   positioned right after the key start.
/// - 手段 / Method：解码 `[0x81, 0xc1]`（fixmap(1) + 非法 tag）。
///   / Decode `[0x81, 0xc1]` (fixmap(1) + an invalid tag).
/// - 判定 / Criteria：错误种类为 `Token(InvalidTag)`，`sum() == 1`。
///   / The kind is `Token(InvalidTag)` and `sum() == 1`.
#[test]
fn error_map_key_invalid_tag_() {
    let config = map_tag_config_();
    let bytes = vec![0x81u8, 0xc1u8];
    match decode_sync_generic_(MapU64U64Parser::new_(), &bytes, &config) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag)
            );
            assert_eq!(error.sum(), 1usize);
        }
        other => panic!("应报 Token(InvalidTag)，实际：{other:?}"),
    }
}

// == 容器型 Option<map>（NeedMapBeginOrNull） ================================

/// 把「自由 map 或显式 null」解码为 `Option<Map<u64, u64>>` 的手写 parser。
///
/// `start()` 直接返回 `DecodeAction::NeedMapBeginOrNull`：nil 走
/// `TokenEvent::Null`（`None`），map 头回退 `NeedMapBegin` 后按
/// `NeedEntryOrEnd` / `NeedValue` 交替推进（`Some`）。
#[derive(Debug)]
struct OptionMapParser {
    state_: OptionMapPhase,
    count_: usize,
    key_: Option<u64>,
    entries_: Vec<(u64, u64)>,
    output_: Option<Option<Vec<(u64, u64)>>>,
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
            count_: 0usize,
            key_: None,
            entries_: Vec::new(),
            output_: None,
        }
    }
}

impl TrMessageDecoder for OptionMapParser {
    type Output = Option<Vec<(u64, u64)>>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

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
                self.count_ = count.ok_or(TrMessageError::UnexpectedToken)?;
                self.state_ = OptionMapPhase::Entries;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            (
                OptionMapPhase::Entries,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => match self.key_.take() {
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
            (OptionMapPhase::Entries, TokenEvent::MapEnd) => {
                if self.count_ != self.entries_.len() {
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

/// 对单组「期望值 + wire」做 1 字节 sync 与真实 async 解码断言。
fn assert_option_map_case_(
    wire: &[u8],
    expected: Option<Vec<(u64, u64)>>,
    config: &MpFormatConfig,
) {
    let decoded = decode_sync_generic_(OptionMapParser::new_(), wire, config)
        .expect("NeedMapBeginOrNull 同步解码不应失败");
    assert_eq!(decoded, expected);
    let async_decoded = decode_async_generic_output_(OptionMapParser::new_(), wire, config)
        .expect("NeedMapBeginOrNull 异步解码不应失败");
    assert_eq!(async_decoded, expected);
}

/// 验证 `NeedMapBeginOrNull` 的 nil / map 双路径（MP 产品机）。
/// Verify both the nil and map paths of `NeedMapBeginOrNull` (MP machine).
///
/// - 目标 / Goal：`start()` 返回 `NeedMapBeginOrNull` 时，nil（`0xc0`）被消费并
///   以 `TokenEvent::Null` 送达 parser（解出 `None`）；普通 map 头回退
///   `NeedMapBegin` 并发 `MapBegin`/entry/`MapEnd`（解出 `Some`）。
///   / With `start()` returning `NeedMapBeginOrNull`, nil (`0xc0`) is consumed
///   and delivered as `TokenEvent::Null` (yielding `None`), while a plain map
///   header falls back to `NeedMapBegin` and emits `MapBegin`/entry/`MapEnd`
///   (yielding `Some`).
/// - 手段 / Method：手写最小 parser `OptionMapParser`，用 1 字节 sync 窗口与
///   真实 async 驱动分别解码三组字节：`[0xc0]`（nil）、`[0x80]`（空 fixmap）、
///   `[0x81, 0x01, 0xcc, 0xc8]`（fixmap(1)，entry 1 → 200）。
///   / Hand-written minimal `OptionMapParser`; three byte inputs are decoded
///   through a one-byte sync window and through real async: `[0xc0]` (nil),
///   `[0x80]` (empty fixmap) and `[0x81, 0x01, 0xcc, 0xc8]` (fixmap(1), entry
///   1 → 200).
/// - 判定 / Criteria：三组分别解出 `None`、`Some(vec![])`、
///   `Some(vec![(1, 200)])`，且 sync 与 async 结果一致、`finish()` 成功。
///   / They decode to `None`, `Some(vec![])` and `Some(vec![(1, 200)])`
///   respectively; sync and async agree and `finish()` succeeds.
#[test]
fn option_map_begin_or_null_decode_() {
    let config = map_tag_config_();
    // nil：`NeedMapBeginOrNull` 探测到 `0xc0`，消费后发 `TokenEvent::Null`。
    assert_option_map_case_(&[0xc0u8], None, &config);
    // 空 map：回退 `NeedMapBegin`，`MapBegin` 后立即由 `NeedEntryOrEnd` 合成
    // `MapEnd`。
    assert_option_map_case_(&[0x80u8], Some(Vec::new()), &config);
    // 1 个 entry：key 1 → value 200（uint8）。
    assert_option_map_case_(
        &[0x81u8, 0x01u8, 0xccu8, 0xc8u8],
        Some(vec![(1u64, 200u64)]),
        &config,
    );
}

// == 序列元素位置的自由 map（ElemKind::Map） ==================================

/// `Vec<Option<Map<u64, u64>>>` 的解码结果。
type OptMapSeq = Vec<Option<Vec<(u64, u64)>>>;

/// 元素位置可以是自由 map（或显式 null）的序列 parser。
///
/// `allow_null_` 为 `false` 时元素动作是
/// `NeedElemOrEnd { elem: ElemKind::Map, allow_null: false }`（`Vec<map>`）；
/// 为 `true` 时是 `allow_null: true`（`Vec<Option<map>>`，null 解成 `None`）。
#[derive(Debug)]
struct MapSeqParser {
    state_: MapSeqPhase,
    allow_null_: bool,
    seq_count_: usize,
    elements_: OptMapSeq,
    map_count_: usize,
    map_key_: Option<u64>,
    map_entries_: Vec<(u64, u64)>,
    output_: Option<OptMapSeq>,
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
            seq_count_: 0usize,
            elements_: Vec::new(),
            map_count_: 0usize,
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
    type Output = OptMapSeq;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (MapSeqPhase::Start, TokenEvent::SeqBegin { count }) => {
                self.seq_count_ = count.ok_or(TrMessageError::UnexpectedToken)?;
                self.state_ = MapSeqPhase::Elements;
                Ok(self.elem_action_())
            }
            (MapSeqPhase::Elements, TokenEvent::Null) => {
                self.elements_.push(None);
                Ok(self.elem_action_())
            }
            (MapSeqPhase::Elements, TokenEvent::MapBegin { count }) => {
                self.map_count_ = count.ok_or(TrMessageError::UnexpectedToken)?;
                self.state_ = MapSeqPhase::MapEntries;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                })
            }
            (
                MapSeqPhase::MapEntries,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => match self.map_key_.take() {
                None => {
                    self.map_key_ = Some(value);
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
                Some(key) => {
                    self.map_entries_.push((key, value));
                    Ok(DecodeAction::NeedEntryOrEnd {
                        key: ::abs_denco::message::ElemKind::Value(TokenKind::U64),
                    })
                }
            },
            (MapSeqPhase::MapEntries, TokenEvent::MapEnd) => {
                if self.map_count_ != self.map_entries_.len() {
                    return Err(TrMessageError::CountMismatch);
                }
                self.elements_
                    .push(Some(core::mem::take(&mut self.map_entries_)));
                self.state_ = MapSeqPhase::Elements;
                Ok(self.elem_action_())
            }
            (MapSeqPhase::Elements, TokenEvent::SeqEnd) => {
                if self.seq_count_ != self.elements_.len() {
                    return Err(TrMessageError::CountMismatch);
                }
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
    expected: OptMapSeq,
    allow_null: bool,
    config: &MpFormatConfig,
) {
    let decoded = decode_sync_generic_(MapSeqParser::new_(allow_null), wire, config)
        .expect("ElemKind::Map 同步解码不应失败");
    assert_eq!(decoded, expected);
    let async_decoded = decode_async_generic_output_(MapSeqParser::new_(allow_null), wire, config)
        .expect("ElemKind::Map 异步解码不应失败");
    assert_eq!(async_decoded, expected);
}

/// 验证序列元素位置自由 map（`ElemKind::Map`）的解码（MP 产品机）。
/// Verify free-map elements (`ElemKind::Map`) in a sequence (MP machine).
///
/// - 目标 / Goal：Seq 元素返回 `NeedElemOrEnd { elem: ElemKind::Map,
///   allow_null: false }` 时，token 层读普通 MP map 头（与 struct layout
///   无关）、push Map 帧并发 `MapBegin { count }`；entry 走 `NeedEntryOrEnd`，
///   计数用尽合成 `MapEnd` 后回到外层 `NeedElemOrEnd`，最后 `SeqEnd` 收尾。
///   / With `NeedElemOrEnd { elem: ElemKind::Map, allow_null: false }` the token
///   layer reads a plain MP map header (independent of struct layout), pushes a
///   Map frame and emits `MapBegin { count }`; entries go through
///   `NeedEntryOrEnd`, `MapEnd` is synthesized when the count is exhausted, the
///   outer `NeedElemOrEnd` resumes and `SeqEnd` closes the sequence.
/// - 手段 / Method：手写 `MapSeqParser` + 1 字节窗口 sync 与真实 async 解码三组
///   字节：`[{1:2},{}]`（`92 81 01 02 80`）、`[]`（`90`）、以及 map16 头元素
///   `[{1:2}]`（`91 de 00 01 01 02`，头 3 字节跨 feed 验证
///   `active_header_` 的 Progress）。
///   / Hand-written `MapSeqParser` decodes three byte inputs through a one-byte
///   sync window and real async: `[{1:2},{}]` (`92 81 01 02 80`), `[]` (`90`)
///   and a map16-header element `[{1:2}]` (`91 de 00 01 01 02`, whose 3-byte
///   header crosses feeds to exercise `active_header_` Progress).
/// - 判定 / Criteria：三组分别解出 `[Some([(1,2)]), Some([])]`、`[]`、
///   `[Some([(1,2)])]`，且 sync 与 async 一致、`finish()` 成功。
///   / They decode to `[Some([(1,2)]), Some([])]`, `[]` and `[Some([(1,2)])]`
///   respectively; sync and async agree and `finish()` succeeds.
#[test]
fn elem_map_in_seq_decode_() {
    let config = map_tag_config_();
    assert_map_seq_case_(
        &[0x92u8, 0x81u8, 0x01u8, 0x02u8, 0x80u8],
        vec![Some(vec![(1u64, 2u64)]), Some(Vec::new())],
        false,
        &config,
    );
    assert_map_seq_case_(&[0x90u8], Vec::new(), false, &config);
    assert_map_seq_case_(
        &[0x91u8, 0xdeu8, 0x00u8, 0x01u8, 0x01u8, 0x02u8],
        vec![Some(vec![(1u64, 2u64)])],
        false,
        &config,
    );
}

/// 验证 `Vec<Option<map>>` 元素位置的显式 null（`ElemKind::Map` + allow_null）。
/// Verify the explicit null at a `Vec<Option<map>>` element position.
///
/// - 目标 / Goal：`NeedElemOrEnd { elem: ElemKind::Map, allow_null: true }` 下
///   元素位置是 nil 时，token 层消费 `0xc0`、计入外层 Seq 元素并发出
///   `TokenEvent::Null`（与 Struct/Seq 容器元素一致），parser 解出 `None`；
///   后续 map 元素仍正常解出 `Some`。
///   / Under `NeedElemOrEnd { elem: ElemKind::Map, allow_null: true }`, a nil at
///   the element position is consumed, counted into the outer sequence and
///   emitted as `TokenEvent::Null` (matching Struct/Seq container elements), so
///   the parser yields `None`; a following map element still yields `Some`.
/// - 手段 / Method：手写 `MapSeqParser(allow_null = true)`，1 字节窗口 sync 与
///   真实 async 解码 `[null,{1:2}]`（`92 c0 81 01 02`）。
///   / Hand-written `MapSeqParser(allow_null = true)` decodes
///   `[null,{1:2}]` (`92 c0 81 01 02`) through a one-byte window and real async.
/// - 判定 / Criteria：解出 `[None, Some([(1,2)])]`，sync 与 async 一致。
///   / The output is `[None, Some([(1,2)])]` and sync agrees with async.
#[test]
fn elem_map_or_null_in_seq_decode_() {
    let config = map_tag_config_();
    assert_map_seq_case_(
        &[0x92u8, 0xc0u8, 0x81u8, 0x01u8, 0x02u8],
        vec![None, Some(vec![(1u64, 2u64)])],
        true,
        &config,
    );
}
