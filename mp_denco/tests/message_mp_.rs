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
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine},
    message::{
        DecodeAction, DuplicatePolicy, EncodeAck, EncodeAction, FieldKey, FieldRef, MessageConfig,
        OptionRepr, OrderPolicy, TagWidth, TokenEvent, TokenKind, TrMessageDecoder,
        TrMessageEncoder, TrMessageError, UnknownPolicy, ValueRef,
    },
};
use abs_str::String as AbsString;
use mp_denco::{
    MpDecodeKind, MpEncodeError,
    message::{
        MpDecodeState, MpEncodeState, MpFormatConfig, MpMessageDecodeError, MpMessageDecodeKind,
        MpMessageDecoder, MpMessageEncoder, MpStructLayout,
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
                    value: ValueRef::U64(value.id_),
                },
                1usize => EncodeAction::WriteField {
                    field: message_field_ref_(1usize),
                    key_width,
                    kind: TokenKind::String,
                    value: ValueRef::String(&value.title_),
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
                        Some(Some(inner)) => ValueRef::U64(inner),
                        Some(None) | None => ValueRef::Null,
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

/// 1 字节输出窗口同步编码。
fn encode_sync_bytes_(
    message: &Message,
    config: &MpFormatConfig,
) -> Result<Vec<u8>, MpEncodeError> {
    let mut generator = MessageGen::new_(message);
    let mut state = MpEncodeState::new();
    let mut machine = MpMessageEncoder::new(&mut generator, &mut state, config);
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
/// `MpMessageDecodeKind::Token(UnexpectedEof)`，偏移为已消费字节数。
fn decode_sync_bytes_(bytes: &[u8], config: &MpFormatConfig) -> Result<Message, DecodeFailure> {
    let mut parser = MessageParser::new_(config);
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

/// 真实异步编码（1 字节 demand 的 `SliceBuffWrite`）。
fn encode_async_bytes_(message: &Message, config: &MpFormatConfig) -> Result<Vec<u8>, String> {
    let mut generator = MessageGen::new_(message);
    let mut state = MpEncodeState::new();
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
fn decode_async_bytes_(bytes: &[u8], config: &MpFormatConfig) -> Result<Message, String> {
    let mut parser = MessageParser::new_(config);
    let mut state = MpDecodeState::new();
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
    state: &mut MpEncodeState<'v>,
    config: &MpFormatConfig,
    writer: &mut W,
    cancel: C,
) -> Result<usize, String>
where
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
    <W as TrBuffTryWrite<u8>>::Err: fmt::Display,
{
    let mut machine = MpMessageEncoder::new(generator, state, config);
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
    state: &mut MpDecodeState,
    config: &MpFormatConfig,
    reader: &mut R,
    cancel: C,
) -> Result<(), String>
where
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
    <R as TrBuffTryRead<u8>>::Err: fmt::Display,
{
    let mut machine = MpMessageDecoder::new(parser, state, config);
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
/// - 手段 / Method：用 `MpFormatConfig::array_default()` 编码 Unit 样本并与手写
///   wire 比较，再同步/异步解码。
///   / Encode the Unit sample with `MpFormatConfig::array_default()`, compare to
///   the hand-written wire, then sync/async decode.
/// - 判定 / Criteria：layout 为 `Array`；编码字节等于手写 wire（无 key 字节）；
///   解码等于输入。
///   / layout is `Array`; bytes equal the hand-written wire (no key bytes);
///   decode equals input.
#[test]
fn array_layout_roundtrip_() {
    let config = MpFormatConfig::array_default();
    assert_eq!(config.layout, MpStructLayout::Array);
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
