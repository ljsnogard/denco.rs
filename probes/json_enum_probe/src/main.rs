//! P4 探针：JSON enum（variant 名字符串 key）的 A 风格 parser/generator 组合。
//!
//! 与 P2/P3 的 MP 探针同构，但 wire 格式换成 JSON：
//!
//! - JSON enum 统一写成 2 元数组 `["VariantName", payload]`；unit = `["Unit", null]`；
//!   newtype = `["Num", 42]`；tuple = `["Pair", [7, "x"]]`；
//!   struct variant = `["Record", {"code": 9, "name": "n"}]`；
//! - 原语做两处扩展：解码事件二分（`VariantTag(u32)` 与 `VariantName(&str)` 并列，
//!   parser 同时接受两种）；编码动作携带 tag+name
//!   （`WriteVariantTag { tag, width, name }`），MP token 层写固定宽度 uint，
//!   JSON token 层写字符串 name；
//! - `StructBegin/SeqBegin` 的 count 对 JSON 未知，用 `Option<usize>` 表达；
//! - 复合层（`JParser`/`JGen` + `KindParser`/`KindGen`）与格式无关：只处理语义
//!   token/动作，A 风格子机组合，子机 `Done` 不上抛给产品机；
//! - JSON token 层在本探针实现：解码跨 1 字节窗口保留状态（stage/容器栈/
//!   字段名/变体名解析）；编码按动作逐条物化 JSON 字节（不预生成动作序列）；
//! - 1 字节窗口下同步 `BufReader` 与真实异步 `abs_buff` 共用同一泛型产品机。

use core::{fmt, mem::MaybeUninit, ops::DerefMut, ptr::slice_from_raw_parts_mut};
use std::alloc::Global;

use abs_buff::{
    Demand, SliceBuffRead, SliceBuffWrite, TrBuffRead, TrBuffTryRead, TrBuffTryWrite, TrBuffWrite,
    buffer::{TrSegmMut, TrSegmRef},
    error::TrTaggedError,
};
use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};
use abs_str::String as AbsString;
use json_denco::{
    JsonDecodeError, JsonDecodeKind, JsonEncodeError,
    de::{StrDecoder, U64Decoder},
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用户类型（JSON 小图，不含嵌套/字节）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 顶层用户类型：`id` 数字 + `kind` enum + 两个未知长度数组。
///
/// 字段 key 在 JSON 里是字符串名（MapName layout），`FieldRef` 仍携带 tag/width
/// 以便证明复合层/产品机与格式无关。`nums`/`labels` 在 JSON wire 上是没有
/// count 头的数组，解码侧必须用 `NeedElemOrEnd` 表达「元素 or 数组结束」。
#[derive(Clone, Debug, PartialEq, Eq)]
struct J {
    id_: u64,
    kind_: Kind,
    nums_: Vec<u64>,
    labels_: Vec<AbsString<Global>>,
}

/// JSON enum：wire 统一为 2 元数组 `["VariantName", payload]`。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Unit,
    Num(u64),
    Text(AbsString<Global>),
    Pair(u64, AbsString<Global>),
    Record { code: u64, name: AbsString<Global> },
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 原语（沿用 pg_probe 原语，并做 VariantName / WriteVariantTag{name} 扩展）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    U64,
    String,
    /// union 的 unit payload（JSON `null`）。
    Unit,
}

/// 解码侧字段 key：JSON 用 `Name`，`Tag` 仅为同时支持 MP 语义而保留。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKey<'k> {
    Name(&'k str),
    /// JSON token 层不构造（只发 `Name`）；parser 同时接受 tag key。
    #[allow(dead_code)]
    Tag(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    U64(u64),
    String(AbsString<Global>),
    /// unit payload 的 nil 值（JSON `null`）。
    Null,
}

/// 字节层 → 复合层：语义 token。
///
/// `VariantTag` 与 `VariantName` 并列：MP 发前者，JSON 发后者；parser 同时接受。
#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenEvent<'k> {
    StructBegin {
        count: Option<usize>,
    },
    StructEnd,
    SeqBegin {
        count: Option<usize>,
    },
    SeqEnd,
    /// JSON token 层不构造（只发 `VariantName`）。
    #[allow(dead_code)]
    VariantTag(u32),
    VariantName(&'k str),
    FieldKey(FieldKey<'k>),
    Value {
        kind: TokenKind,
        value: Value,
    },
}

/// 复合层 → 字节层：下一步读什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeAction {
    NeedStructBegin {
        key_width: TagWidth,
    },
    /// v1 生成物不构造（JSON token 层按 `}` 发 `StructEnd`）。
    #[allow(dead_code)]
    NeedStructEnd,
    NeedSeqBegin,
    NeedSeqEnd,
    NeedVariantTag {
        tag_width: TagWidth,
    },
    NeedFieldOrEnd,
    /// 未知长度序列的元素位置：下一 token 可能是元素，也可能是 `SeqEnd`。
    ///
    /// `kind` 是元素 leaf 的语义种类（当前子集 `Vec<T>` 的 `T` 限定为
    /// u64 / str / [u8]；本 JSON 小图只用 u64 / str）。
    NeedElemOrEnd {
        kind: TokenKind,
    },
    NeedValue {
        kind: TokenKind,
    },
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FieldRef {
    index_: usize,
    name_: &'static str,
    tag_: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ValueRef<'v> {
    U64(u64),
    String(&'v str),
    Null,
}

/// 复合层 → 字节层：下一步写什么。
///
/// `WriteVariantTag` 同时携带 `tag`/`width`（MP 用）与 `name`（JSON 用）。
#[derive(Clone, Debug, PartialEq, Eq)]
enum EncodeAction<'v> {
    WriteStructBegin {
        count: usize,
        key_width: TagWidth,
    },
    WriteStructEnd,
    WriteSeqBegin {
        count: usize,
    },
    WriteSeqEnd,
    WriteVariantTag {
        tag: u32,
        width: TagWidth,
        name: &'static str,
    },
    WriteFieldBegin {
        field: FieldRef,
        key_width: TagWidth,
    },
    WriteFieldEnd,
    WriteField {
        field: FieldRef,
        key_width: TagWidth,
        kind: TokenKind,
        value: ValueRef<'v>,
    },
    WriteValue {
        kind: TokenKind,
        value: ValueRef<'v>,
    },
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeAck {
    StructBegin,
    StructEnd,
    SeqBegin,
    SeqEnd,
    VariantTag,
    FieldBegin,
    FieldEnd,
    Field,
    Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrMessageError {
    UnexpectedToken,
    WrongType,
    UnknownField,
    UnknownVariant,
    DuplicateField,
    CountMismatch,
    MissingField,
}

/// tag / key 的固定宽度（协议形状；JSON token 层忽略）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagWidth {
    /// JSON 探针统一用 u32 语义宽度，U16 仅为协议形状保留。
    #[allow(dead_code)]
    U16,
    U32,
}

impl TagWidth {
    const fn mask_(self) -> u32 {
        match self {
            TagWidth::U16 => 0xffffu32,
            TagWidth::U32 => 0xffff_ffffu32,
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 候选组合 trait（与 pg_probe 相同）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 复合层解码器候选 trait：每类型一个状态机。
///
/// 父机以 `Option<子机>` 持有嵌套类型；子机返回 [`DecodeAction::Done`] 时父机
/// 拦截、`finish()` 取回 Output 后继续收尾。`TAG_WIDTH` 是类型级配置。
trait TrMessageDecoder {
    /// 解码产物。
    type Output;

    /// 该类型字段 key 的固定宽度（JSON token 层忽略）。
    const TAG_WIDTH: TagWidth;

    /// 首个动作。
    fn start(&self) -> DecodeAction;

    /// 消费一个语义 token，返回下一步动作。
    ///
    /// # Errors
    ///
    /// schema 语义错误返回 [`TrMessageError`]。
    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError>;

    /// 取出解码结果；尚未完成时把 parser 原样返回。
    ///
    /// # Errors
    ///
    /// parser 未到达 `Done` 时返回 `Err(self)`。
    fn finish(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}

/// 复合层编码器候选 trait：每类型一个 cursor/状态机。
trait TrMessageEncoder<'v> {
    /// 该类型字段 key 的固定宽度（JSON token 层忽略）。
    const TAG_WIDTH: TagWidth;

    /// 产生下一个编码动作（真实 cursor，不预生成计划）。
    fn next(&mut self) -> EncodeAction<'v>;

    /// 接收上一个动作的完成回报，推进 cursor。
    fn ack(&mut self, ack: EncodeAck);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// tag / 名字常量（复合层与格式无关；JSON 只用名字，tag 仅被携带）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// FNV-1a 32 位哈希的增量版本：从 `hash` 继续吃 `bytes`。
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

/// FNV-1a 32 位哈希。
const fn fnv1a32_(bytes: &[u8]) -> u32 {
    fnv1a32_update_(0x811c_9dc5u32, bytes)
}

/// 在 const 上下文中计算 tag 数组（FNV-1a + 值域截断 + salt 冲突重哈希）。
const fn resolve_tags_<const N: usize>(width: TagWidth, names: [&'static str; N]) -> [u32; N] {
    let mask = width.mask_();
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

/// `J` 的字段 key 宽度（JSON 忽略，仅协议形状）。
const J_TAG_WIDTH: TagWidth = TagWidth::U32;

/// `J` 的字段个数。
const J_FIELD_COUNT: usize = 4usize;

/// `J` 的字段名（JSON wire 顺序）。
const J_FIELD_NAMES: [&str; J_FIELD_COUNT] = ["id", "kind", "nums", "labels"];

/// `J` 字段 tag（u32 值域）。
const J_FIELD_TAGS: [u32; J_FIELD_COUNT] = resolve_tags_(J_TAG_WIDTH, J_FIELD_NAMES);

/// `Kind` 的 variant tag / 字段 key 宽度（JSON 忽略）。
const KIND_TAG_WIDTH: TagWidth = TagWidth::U32;

/// `Kind` union 的固定 arity：`["VariantName", payload]`。
const KIND_UNION_ARITY: usize = 2usize;

/// `Kind` 的 variant 个数。
const KIND_VARIANT_COUNT: usize = 5usize;

/// `Kind` 的 variant 名（JSON wire 顺序 = 枚举顺序）。
const KIND_VARIANT_NAMES: [&str; KIND_VARIANT_COUNT] = ["Unit", "Num", "Text", "Pair", "Record"];

/// `Kind` 的 variant tag（JSON 忽略；MP 语义用）。
const KIND_TAGS: [u32; KIND_VARIANT_COUNT] = resolve_tags_(KIND_TAG_WIDTH, KIND_VARIANT_NAMES);

/// `Pair` payload tuple 的固定 arity。
const PAIR_ARITY: usize = 2usize;

/// `Record` payload struct 的字段 key 宽度（JSON 忽略）。
const RECORD_TAG_WIDTH: TagWidth = TagWidth::U32;

/// `Record` payload 字段个数。
const RECORD_FIELD_COUNT: usize = 2usize;

/// `Record` payload 字段名。
const RECORD_FIELD_NAMES: [&str; RECORD_FIELD_COUNT] = ["code", "name"];

/// `Record` payload 字段 tag（JSON 忽略；MP 语义用）。
const RECORD_FIELD_TAGS: [u32; RECORD_FIELD_COUNT] =
    resolve_tags_(RECORD_TAG_WIDTH, RECORD_FIELD_NAMES);

/// 按名字反查 `J` 字段下标。
fn j_field_index_by_name_(name: &str) -> Option<usize> {
    J_FIELD_NAMES
        .iter()
        .position(|candidate| *candidate == name)
}

/// 按 tag 反查 `J` 字段下标。
fn j_field_index_by_tag_(tag: u32) -> Option<usize> {
    J_FIELD_TAGS.iter().position(|candidate| *candidate == tag)
}

/// 构造 `J` 第 `index` 个字段的编码侧身份。
fn j_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index_: index,
        name_: J_FIELD_NAMES[index],
        tag_: J_FIELD_TAGS[index],
    }
}

/// 按名字反查 `Kind` 的 variant 下标。
fn kind_variant_index_by_name_(name: &str) -> Option<usize> {
    KIND_VARIANT_NAMES
        .iter()
        .position(|candidate| *candidate == name)
}

/// 按 tag 反查 `Kind` 的 variant 下标。
fn kind_variant_index_by_tag_(tag: u32) -> Option<usize> {
    KIND_TAGS.iter().position(|candidate| *candidate == tag)
}

/// 取 `Kind` 值对应的 variant 下标（编码侧）。
fn kind_index_(kind: &Kind) -> usize {
    match kind {
        Kind::Unit => 0usize,
        Kind::Num(_) => 1usize,
        Kind::Text(_) => 2usize,
        Kind::Pair(..) => 3usize,
        Kind::Record { .. } => 4usize,
    }
}

/// 返回 `Kind` 的 variant 名（打印用）。
fn kind_label_(kind: &Kind) -> &'static str {
    KIND_VARIANT_NAMES[kind_index_(kind)]
}

/// 按名字反查 `Record` payload 字段下标。
fn record_field_index_by_name_(name: &str) -> Option<usize> {
    RECORD_FIELD_NAMES
        .iter()
        .position(|candidate| *candidate == name)
}

/// 按 tag 反查 `Record` payload 字段下标。
fn record_field_index_by_tag_(tag: u32) -> Option<usize> {
    RECORD_FIELD_TAGS
        .iter()
        .position(|candidate| *candidate == tag)
}

/// 构造 `Record` payload 第 `index` 个字段的编码侧身份。
fn record_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index_: index,
        name_: RECORD_FIELD_NAMES[index],
        tag_: RECORD_FIELD_TAGS[index],
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：J 的 parser / generator（A 风格，真实状态机）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `J` 解码 parser 的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JDecodeState {
    Start,
    Fields,
    IdValue,
    KindActive,
    NumsBegin,
    NumsElem,
    LabelsBegin,
    LabelsElem,
    Done,
}

/// `J` 的解码 parser：对象字段 + `kind` enum 子机。
struct JParser {
    state_: JDecodeState,
    seen_: [bool; J_FIELD_COUNT],
    id_: Option<u64>,
    kind_parser_: Option<KindParser>,
    kind_value_: Option<Kind>,
    nums_: Vec<u64>,
    labels_: Vec<AbsString<Global>>,
    output_: Option<J>,
}

impl JParser {
    fn new_() -> Self {
        JParser {
            state_: JDecodeState::Start,
            seen_: [false; J_FIELD_COUNT],
            id_: None,
            kind_parser_: None,
            kind_value_: None,
            nums_: Vec::new(),
            labels_: Vec::new(),
            output_: None,
        }
    }

    /// 字段值完成后的公共收尾：统一回到 `NeedFieldOrEnd`。
    fn after_value_(&mut self) -> DecodeAction {
        self.state_ = JDecodeState::Fields;
        DecodeAction::NeedFieldOrEnd
    }

    /// 记录一个已接受的字段 key（重复检查）。
    fn take_field_(&mut self, index: usize) -> Result<(), TrMessageError> {
        if self.seen_[index] {
            return Err(TrMessageError::DuplicateField);
        }
        self.seen_[index] = true;
        Ok(())
    }
}

impl TrMessageDecoder for JParser {
    type Output = J;

    const TAG_WIDTH: TagWidth = J_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (JDecodeState::Start, TokenEvent::StructBegin { count }) => {
                if let Some(count) = count
                    && count != J_FIELD_COUNT
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = JDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (JDecodeState::Fields, TokenEvent::FieldKey(key)) => {
                let index = match key {
                    FieldKey::Name(name) => j_field_index_by_name_(name),
                    FieldKey::Tag(tag) => j_field_index_by_tag_(tag),
                }
                .ok_or(TrMessageError::UnknownField)?;
                self.take_field_(index)?;
                match index {
                    1usize => {
                        let child = KindParser::new_();
                        let action = child.start();
                        self.kind_parser_ = Some(child);
                        self.state_ = JDecodeState::KindActive;
                        Ok(action)
                    }
                    2usize => {
                        self.state_ = JDecodeState::NumsBegin;
                        Ok(DecodeAction::NeedSeqBegin)
                    }
                    3usize => {
                        self.state_ = JDecodeState::LabelsBegin;
                        Ok(DecodeAction::NeedSeqBegin)
                    }
                    _ => {
                        self.state_ = JDecodeState::IdValue;
                        Ok(DecodeAction::NeedValue {
                            kind: TokenKind::U64,
                        })
                    }
                }
            }
            (
                JDecodeState::IdValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                Ok(self.after_value_())
            }
            (JDecodeState::IdValue, TokenEvent::Value { .. }) => Err(TrMessageError::WrongType),
            (JDecodeState::NumsBegin, TokenEvent::SeqBegin { count: _ }) => {
                // 未知长度数组：parser 不记录 count/left，只表达「元素 or 结束」。
                self.state_ = JDecodeState::NumsElem;
                Ok(DecodeAction::NeedElemOrEnd {
                    kind: TokenKind::U64,
                })
            }
            (
                JDecodeState::NumsElem,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.nums_.push(value);
                Ok(DecodeAction::NeedElemOrEnd {
                    kind: TokenKind::U64,
                })
            }
            (JDecodeState::NumsElem, TokenEvent::Value { .. }) => Err(TrMessageError::WrongType),
            (JDecodeState::NumsElem, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            (JDecodeState::LabelsBegin, TokenEvent::SeqBegin { count: _ }) => {
                self.state_ = JDecodeState::LabelsElem;
                Ok(DecodeAction::NeedElemOrEnd {
                    kind: TokenKind::String,
                })
            }
            (
                JDecodeState::LabelsElem,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: Value::String(value),
                },
            ) => {
                self.labels_.push(value);
                Ok(DecodeAction::NeedElemOrEnd {
                    kind: TokenKind::String,
                })
            }
            (JDecodeState::LabelsElem, TokenEvent::Value { .. }) => Err(TrMessageError::WrongType),
            (JDecodeState::LabelsElem, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            (JDecodeState::KindActive, event) => {
                // A 风格组合：转发给 enum 子机，Done 由父机拦截。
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
                let value = child.finish().map_err(|_| TrMessageError::MissingField)?;
                self.kind_value_ = Some(value);
                Ok(self.after_value_())
            }
            (JDecodeState::Fields, TokenEvent::StructEnd) => {
                if !self.seen_.iter().all(|seen| *seen) {
                    return Err(TrMessageError::MissingField);
                }
                let id = self.id_.take().ok_or(TrMessageError::MissingField)?;
                let kind = self
                    .kind_value_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                let nums = core::mem::take(&mut self.nums_);
                let labels = core::mem::take(&mut self.labels_);
                self.output_ = Some(J {
                    id_: id,
                    kind_: kind,
                    nums_: nums,
                    labels_: labels,
                });
                self.state_ = JDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<J, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `J` 编码 generator 的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JEncodeState {
    Start,
    Fields,
    KindActive,
    KindEnd,
    NumsBegin,
    NumsElem,
    NumsEnd,
    LabelsBegin,
    LabelsElem,
    LabelsEnd,
    End,
    Done,
}

/// `J` 的编码 generator：真实 cursor，`kind` 字段委托 `KindGen`。
///
/// `nums`/`labels` 由 generator 权威给出长度（`WriteSeqBegin{count}`），编码侧
/// 不需要析取动作：`NeedElemOrEnd` 只服务于未知长度的解码方向。
struct JGen<'v> {
    value_: &'v J,
    state_: JEncodeState,
    cursor_: usize,
    elem_index_: usize,
    kind_gen_: Option<KindGen<'v>>,
}

impl<'v> JGen<'v> {
    fn new_(value: &'v J) -> Self {
        JGen {
            value_: value,
            state_: JEncodeState::Start,
            cursor_: 0usize,
            elem_index_: 0usize,
            kind_gen_: None,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for JGen<'v> {
    const TAG_WIDTH: TagWidth = J_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v J = self.value_;
        let key_width = Self::TAG_WIDTH;
        match self.state_ {
            JEncodeState::Start => EncodeAction::WriteStructBegin {
                count: J_FIELD_COUNT,
                key_width,
            },
            JEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: j_field_ref_(0usize),
                    key_width,
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value.id_),
                },
                1usize => EncodeAction::WriteFieldBegin {
                    field: j_field_ref_(1usize),
                    key_width,
                },
                2usize => EncodeAction::WriteFieldBegin {
                    field: j_field_ref_(2usize),
                    key_width,
                },
                3usize => EncodeAction::WriteFieldBegin {
                    field: j_field_ref_(3usize),
                    key_width,
                },
                _ => {
                    self.state_ = JEncodeState::End;
                    EncodeAction::WriteStructEnd
                }
            },
            JEncodeState::KindActive => {
                // 委托 enum 子机；子机 Done 时父机发字段收尾。
                let action = match self.kind_gen_.as_mut() {
                    Some(child) => child.next(),
                    None => return EncodeAction::Done,
                };
                if action != EncodeAction::Done {
                    action
                } else {
                    self.state_ = JEncodeState::KindEnd;
                    EncodeAction::WriteFieldEnd
                }
            }
            JEncodeState::KindEnd => EncodeAction::WriteFieldEnd,
            JEncodeState::NumsBegin => EncodeAction::WriteSeqBegin {
                count: value.nums_.len(),
            },
            JEncodeState::NumsElem => {
                if self.elem_index_ < value.nums_.len() {
                    EncodeAction::WriteValue {
                        kind: TokenKind::U64,
                        value: ValueRef::U64(value.nums_[self.elem_index_]),
                    }
                } else {
                    self.state_ = JEncodeState::NumsEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            JEncodeState::NumsEnd => EncodeAction::WriteFieldEnd,
            JEncodeState::LabelsBegin => EncodeAction::WriteSeqBegin {
                count: value.labels_.len(),
            },
            JEncodeState::LabelsElem => {
                if self.elem_index_ < value.labels_.len() {
                    EncodeAction::WriteValue {
                        kind: TokenKind::String,
                        value: ValueRef::String(&value.labels_[self.elem_index_]),
                    }
                } else {
                    self.state_ = JEncodeState::LabelsEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            JEncodeState::LabelsEnd => EncodeAction::WriteFieldEnd,
            JEncodeState::End => EncodeAction::WriteStructEnd,
            JEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (JEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = JEncodeState::Fields;
            }
            (JEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (JEncodeState::Fields, EncodeAck::FieldBegin) => match self.cursor_ {
                1usize => {
                    let value: &'v J = self.value_;
                    self.kind_gen_ = Some(KindGen::new_(&value.kind_));
                    self.state_ = JEncodeState::KindActive;
                }
                2usize => {
                    self.state_ = JEncodeState::NumsBegin;
                }
                3usize => {
                    self.state_ = JEncodeState::LabelsBegin;
                }
                _ => {}
            },
            (JEncodeState::KindActive, ack) => {
                if let Some(child) = self.kind_gen_.as_mut() {
                    child.ack(ack);
                }
            }
            (JEncodeState::KindEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = 2usize;
                self.state_ = JEncodeState::Fields;
            }
            (JEncodeState::NumsBegin, EncodeAck::SeqBegin) => {
                self.elem_index_ = 0usize;
                self.state_ = JEncodeState::NumsElem;
            }
            (JEncodeState::NumsElem, EncodeAck::Value) => {
                self.elem_index_ += 1usize;
            }
            (JEncodeState::NumsEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = 3usize;
                self.state_ = JEncodeState::Fields;
            }
            (JEncodeState::LabelsBegin, EncodeAck::SeqBegin) => {
                self.elem_index_ = 0usize;
                self.state_ = JEncodeState::LabelsElem;
            }
            (JEncodeState::LabelsElem, EncodeAck::Value) => {
                self.elem_index_ += 1usize;
            }
            (JEncodeState::LabelsEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = J_FIELD_COUNT;
                self.state_ = JEncodeState::Fields;
            }
            (JEncodeState::End, EncodeAck::StructEnd) => {
                self.state_ = JEncodeState::Done;
            }
            _ => {}
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：Kind enum 子机（同时接受 VariantTag / VariantName）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Kind` 解码 parser 的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindDecodeState {
    Start,
    Tag,
    UnitValue,
    NumValue,
    TextValue,
    PairBegin,
    PairId,
    PairText,
    PairEnd,
    RecordBegin,
    RecordField,
    RecordCode,
    RecordName,
    UnionEnd,
    Done,
}

/// `Kind` 的解码 parser：union(2) + variant payload 的真实状态机。
///
/// variant 同时按 tag 与名字匹配（JSON 发 `VariantName`，MP 发 `VariantTag`），
/// 证明复合层不感知具体格式的 variant 标识方式。
struct KindParser {
    state_: KindDecodeState,
    output_: Option<Kind>,
    pair_id_: Option<u64>,
    pair_text_: Option<AbsString<Global>>,
    record_seen_: [bool; RECORD_FIELD_COUNT],
    record_fields_left_: usize,
    record_code_: Option<u64>,
    record_name_: Option<AbsString<Global>>,
}

impl KindParser {
    fn new_() -> Self {
        KindParser {
            state_: KindDecodeState::Start,
            output_: None,
            pair_id_: None,
            pair_text_: None,
            record_seen_: [false; RECORD_FIELD_COUNT],
            record_fields_left_: 0usize,
            record_code_: None,
            record_name_: None,
        }
    }

    /// `Record` 字段值完成后的公共收尾：回到等字段状态。
    fn after_record_value_(&mut self) -> DecodeAction {
        self.state_ = KindDecodeState::RecordField;
        DecodeAction::NeedFieldOrEnd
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
            (KindDecodeState::Tag, TokenEvent::VariantTag(tag)) => {
                let Some(index) = kind_variant_index_by_tag_(tag) else {
                    return Err(TrMessageError::UnknownVariant);
                };
                self.enter_variant_(index)
            }
            (KindDecodeState::Tag, TokenEvent::VariantName(name)) => {
                let Some(index) = kind_variant_index_by_name_(name) else {
                    return Err(TrMessageError::UnknownVariant);
                };
                self.enter_variant_(index)
            }
            (
                KindDecodeState::UnitValue,
                TokenEvent::Value {
                    kind: TokenKind::Unit,
                    value: Value::Null,
                },
            ) => {
                self.output_ = Some(Kind::Unit);
                self.state_ = KindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (KindDecodeState::UnitValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (
                KindDecodeState::NumValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.output_ = Some(Kind::Num(value));
                self.state_ = KindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (KindDecodeState::NumValue, TokenEvent::Value { .. }) => Err(TrMessageError::WrongType),
            (
                KindDecodeState::TextValue,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: Value::String(value),
                },
            ) => {
                self.output_ = Some(Kind::Text(value));
                self.state_ = KindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (KindDecodeState::TextValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (KindDecodeState::PairBegin, TokenEvent::SeqBegin { count }) => {
                if let Some(count) = count
                    && count != PAIR_ARITY
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = KindDecodeState::PairId;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (
                KindDecodeState::PairId,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.pair_id_ = Some(value);
                self.state_ = KindDecodeState::PairText;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::String,
                })
            }
            (KindDecodeState::PairId, TokenEvent::Value { .. }) => Err(TrMessageError::WrongType),
            (
                KindDecodeState::PairText,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: Value::String(value),
                },
            ) => {
                self.pair_text_ = Some(value);
                self.state_ = KindDecodeState::PairEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (KindDecodeState::PairText, TokenEvent::Value { .. }) => Err(TrMessageError::WrongType),
            (KindDecodeState::PairEnd, TokenEvent::SeqEnd) => {
                let id = self.pair_id_.take().ok_or(TrMessageError::MissingField)?;
                let text = self.pair_text_.take().ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Kind::Pair(id, text));
                self.state_ = KindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (KindDecodeState::RecordBegin, TokenEvent::StructBegin { count }) => {
                if let Some(count) = count
                    && count != RECORD_FIELD_COUNT
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.record_fields_left_ = RECORD_FIELD_COUNT;
                self.state_ = KindDecodeState::RecordField;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (KindDecodeState::RecordField, TokenEvent::FieldKey(key)) => {
                let index = match key {
                    FieldKey::Name(name) => record_field_index_by_name_(name),
                    FieldKey::Tag(tag) => record_field_index_by_tag_(tag),
                }
                .ok_or(TrMessageError::UnknownField)?;
                if self.record_seen_[index] {
                    return Err(TrMessageError::DuplicateField);
                }
                if self.record_fields_left_ == 0usize {
                    return Err(TrMessageError::UnexpectedToken);
                }
                self.record_seen_[index] = true;
                self.record_fields_left_ -= 1usize;
                if index == 0usize {
                    self.state_ = KindDecodeState::RecordCode;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                } else {
                    self.state_ = KindDecodeState::RecordName;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::String,
                    })
                }
            }
            (
                KindDecodeState::RecordCode,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.record_code_ = Some(value);
                Ok(self.after_record_value_())
            }
            (KindDecodeState::RecordCode, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (
                KindDecodeState::RecordName,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: Value::String(value),
                },
            ) => {
                self.record_name_ = Some(value);
                Ok(self.after_record_value_())
            }
            (KindDecodeState::RecordName, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (KindDecodeState::RecordField, TokenEvent::StructEnd) => {
                if !self.record_seen_.iter().all(|seen| *seen) || self.record_fields_left_ != 0usize
                {
                    return Err(TrMessageError::MissingField);
                }
                let code = self
                    .record_code_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                let name = self
                    .record_name_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Kind::Record { code, name });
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

impl KindParser {
    /// 按 variant 下标进入对应 payload 状态并返回动作。
    fn enter_variant_(&mut self, index: usize) -> Result<DecodeAction, TrMessageError> {
        self.state_ = match index {
            0usize => KindDecodeState::UnitValue,
            1usize => KindDecodeState::NumValue,
            2usize => KindDecodeState::TextValue,
            3usize => KindDecodeState::PairBegin,
            _ => KindDecodeState::RecordBegin,
        };
        Ok(match index {
            0usize => DecodeAction::NeedValue {
                kind: TokenKind::Unit,
            },
            1usize => DecodeAction::NeedValue {
                kind: TokenKind::U64,
            },
            2usize => DecodeAction::NeedValue {
                kind: TokenKind::String,
            },
            3usize => DecodeAction::NeedSeqBegin,
            _ => DecodeAction::NeedStructBegin {
                key_width: RECORD_TAG_WIDTH,
            },
        })
    }
}

/// `Kind` 编码 generator 的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindEncodeState {
    Start,
    Tag,
    UnitValue,
    NumValue,
    TextValue,
    PairBegin,
    PairId,
    PairText,
    PairEnd,
    RecordBegin,
    RecordField,
    RecordEnd,
    UnionEnd,
    Done,
}

/// `Kind` 的编码 generator：真实 cursor，`WriteVariantTag` 携带 tag+name。
struct KindGen<'v> {
    value_: &'v Kind,
    state_: KindEncodeState,
    cursor_: usize,
}

impl<'v> KindGen<'v> {
    fn new_(value: &'v Kind) -> Self {
        KindGen {
            value_: value,
            state_: KindEncodeState::Start,
            cursor_: 0usize,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for KindGen<'v> {
    const TAG_WIDTH: TagWidth = KIND_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v Kind = self.value_;
        let tag_width = Self::TAG_WIDTH;
        match self.state_ {
            KindEncodeState::Start => EncodeAction::WriteSeqBegin {
                count: KIND_UNION_ARITY,
            },
            KindEncodeState::Tag => {
                let index = kind_index_(value);
                EncodeAction::WriteVariantTag {
                    tag: KIND_TAGS[index],
                    width: tag_width,
                    name: KIND_VARIANT_NAMES[index],
                }
            }
            KindEncodeState::UnitValue => EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            },
            KindEncodeState::NumValue => match value {
                Kind::Num(num) => EncodeAction::WriteValue {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(*num),
                },
                _ => unreachable!("NumValue 状态只服务于 Num variant"),
            },
            KindEncodeState::TextValue => match value {
                Kind::Text(text) => EncodeAction::WriteValue {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
                _ => unreachable!("TextValue 状态只服务于 Text variant"),
            },
            KindEncodeState::PairBegin => EncodeAction::WriteSeqBegin { count: PAIR_ARITY },
            KindEncodeState::PairId => match value {
                Kind::Pair(id, _) => EncodeAction::WriteValue {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(*id),
                },
                _ => unreachable!("PairId 状态只服务于 Pair variant"),
            },
            KindEncodeState::PairText => match value {
                Kind::Pair(_, text) => EncodeAction::WriteValue {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
                _ => unreachable!("PairText 状态只服务于 Pair variant"),
            },
            KindEncodeState::PairEnd => EncodeAction::WriteSeqEnd,
            KindEncodeState::RecordBegin => EncodeAction::WriteStructBegin {
                count: RECORD_FIELD_COUNT,
                key_width: RECORD_TAG_WIDTH,
            },
            KindEncodeState::RecordField => match self.cursor_ {
                0usize => match value {
                    Kind::Record { code, .. } => EncodeAction::WriteField {
                        field: record_field_ref_(0usize),
                        key_width: RECORD_TAG_WIDTH,
                        kind: TokenKind::U64,
                        value: ValueRef::U64(*code),
                    },
                    _ => unreachable!("RecordField 状态只服务于 Record variant"),
                },
                1usize => match value {
                    Kind::Record { name, .. } => EncodeAction::WriteField {
                        field: record_field_ref_(1usize),
                        key_width: RECORD_TAG_WIDTH,
                        kind: TokenKind::String,
                        value: ValueRef::String(name),
                    },
                    _ => unreachable!("RecordField 状态只服务于 Record variant"),
                },
                _ => {
                    self.state_ = KindEncodeState::RecordEnd;
                    EncodeAction::WriteStructEnd
                }
            },
            KindEncodeState::RecordEnd => EncodeAction::WriteStructEnd,
            KindEncodeState::UnionEnd => EncodeAction::WriteSeqEnd,
            KindEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        let value: &'v Kind = self.value_;
        match (self.state_, ack) {
            (KindEncodeState::Start, EncodeAck::SeqBegin) => {
                self.state_ = KindEncodeState::Tag;
            }
            (KindEncodeState::Tag, EncodeAck::VariantTag) => {
                self.state_ = match value {
                    Kind::Unit => KindEncodeState::UnitValue,
                    Kind::Num(_) => KindEncodeState::NumValue,
                    Kind::Text(_) => KindEncodeState::TextValue,
                    Kind::Pair(..) => KindEncodeState::PairBegin,
                    Kind::Record { .. } => KindEncodeState::RecordBegin,
                };
            }
            (KindEncodeState::UnitValue, EncodeAck::Value) => {
                self.state_ = KindEncodeState::UnionEnd;
            }
            (KindEncodeState::NumValue, EncodeAck::Value) => {
                self.state_ = KindEncodeState::UnionEnd;
            }
            (KindEncodeState::TextValue, EncodeAck::Value) => {
                self.state_ = KindEncodeState::UnionEnd;
            }
            (KindEncodeState::PairBegin, EncodeAck::SeqBegin) => {
                self.state_ = KindEncodeState::PairId;
            }
            (KindEncodeState::PairId, EncodeAck::Value) => {
                self.state_ = KindEncodeState::PairText;
            }
            (KindEncodeState::PairText, EncodeAck::Value) => {
                self.state_ = KindEncodeState::PairEnd;
            }
            (KindEncodeState::PairEnd, EncodeAck::SeqEnd) => {
                self.state_ = KindEncodeState::UnionEnd;
            }
            (KindEncodeState::RecordBegin, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = KindEncodeState::RecordField;
            }
            (KindEncodeState::RecordField, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (KindEncodeState::RecordEnd, EncodeAck::StructEnd) => {
                self.state_ = KindEncodeState::UnionEnd;
            }
            (KindEncodeState::UnionEnd, EncodeAck::SeqEnd) => {
                self.state_ = KindEncodeState::Done;
            }
            _ => {}
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 错误
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorKind {
    Json(JsonDecodeKind),
    Message(TrMessageError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProbeError {
    kind_: ErrorKind,
    read_: usize,
    sum_: usize,
}

impl ProbeError {
    fn new_(kind: ErrorKind, read: usize, sum: usize) -> Self {
        ProbeError {
            kind_: kind,
            read_: read,
            sum_: sum,
        }
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "json enum 产品机错误（{:?}），本次读取 {}，累计 {} 字节",
            self.kind_, self.read_, self.sum_
        )
    }
}

impl core::error::Error for ProbeError {}

impl TrDecodeError for ProbeError {
    fn read(&self) -> usize {
        self.read_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// JSON 解码 token 层
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// JSON 解码容器帧。
enum DecodeFrame {
    Struct {
        entries_: usize,
    },
    Seq {
        entries_: usize,
        /// 本 seq 是否已消费「元素前逗号」；跨 feed 保留，且与 struct 字段的
        /// 逗号状态完全独立。
        comma_done_: bool,
    },
}

/// 正在增量解码的 JSON 叶子。
enum PendingLeaf {
    U64(U64Decoder),
    Str(StrDecoder),
}

/// 叶子解码完成后的派发上下文。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeafContext {
    FieldName,
    VariantName,
    StringValue,
    U64Value,
}

enum LeafOutput {
    U64(u64),
    Str(AbsString<Global>),
}

impl PendingLeaf {
    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
        match self {
            PendingLeaf::U64(decoder) => decoder.machine().feed(rx),
            PendingLeaf::Str(decoder) => decoder.machine().feed(rx),
        }
    }

    #[allow(clippy::result_large_err)]
    fn take_output_(self) -> Result<LeafOutput, Self> {
        match self {
            PendingLeaf::U64(decoder) => decoder
                .try_into_output()
                .map(LeafOutput::U64)
                .map_err(PendingLeaf::U64),
            PendingLeaf::Str(decoder) => decoder
                .try_into_output()
                .map(LeafOutput::Str)
                .map_err(PendingLeaf::Str),
        }
    }
}

/// 判断字节是否为 JSON 允许的结构性空白。
fn is_json_ws_(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// JSON 解码 token 层状态：容器栈、活跃叶子、字段名/变体名/值派发上下文。
struct JsonDecodeState {
    stack_: Vec<DecodeFrame>,
    pending_leaf_: Option<PendingLeaf>,
    leaf_context_: LeafContext,
    null_pos_: Option<usize>,
    colon_pending_: bool,
    /// struct 字段间的逗号状态（仅 `NeedFieldOrEnd` 使用；seq 的逗号状态在各自
    /// `DecodeFrame::Seq` 里，两者互不干扰）。
    field_comma_done_: bool,
    total_: usize,
}

impl JsonDecodeState {
    fn new_() -> Self {
        JsonDecodeState {
            stack_: Vec::new(),
            pending_leaf_: None,
            leaf_context_: LeafContext::FieldName,
            null_pos_: None,
            colon_pending_: false,
            field_comma_done_: false,
            total_: 0usize,
        }
    }
}

/// 泛型化的 JSON 解码产品机：token 语法 + parser 引用 + 累计偏移。
struct JsonMessageDecoder<'a, P: TrMessageDecoder> {
    parser_: &'a mut P,
    state_: &'a mut JsonDecodeState,
    action_: DecodeAction,
}

impl<P: TrMessageDecoder> JsonMessageDecoder<'_, P> {
    fn progress_(&mut self, read: usize, needed: usize) -> DecodeMachineStatus {
        self.state_.total_ += read;
        DecodeMachineStatus::Progress { read, needed }
    }

    fn syntax_(&self, read: usize) -> ProbeError {
        ProbeError::new_(
            ErrorKind::Json(JsonDecodeKind::InvalidSyntax),
            read,
            self.state_.total_ + read,
        )
    }

    fn emit_(&mut self, event: TokenEvent<'_>, read: usize) -> Result<(), ProbeError> {
        self.action_ = self.parser_.on_event(event).map_err(|err| {
            ProbeError::new_(ErrorKind::Message(err), read, self.state_.total_ + read)
        })?;
        Ok(())
    }

    fn consume_element_(&mut self) {
        if let Some(DecodeFrame::Seq { entries_, .. }) = self.state_.stack_.last_mut() {
            *entries_ += 1usize;
        }
    }

    fn consume_key_(&mut self) {
        if let Some(DecodeFrame::Struct { entries_ }) = self.state_.stack_.last_mut() {
            *entries_ += 1usize;
        }
    }

    /// 清空当前 seq 帧的「已消费元素前逗号」标记。
    fn clear_seq_comma_(&mut self) {
        if let Some(DecodeFrame::Seq { comma_done_, .. }) = self.state_.stack_.last_mut() {
            *comma_done_ = false;
        }
    }

    /// 取当前 top seq 帧的 `(entries, comma_done)`。
    fn seq_state_(&self) -> Option<(usize, bool)> {
        match self.state_.stack_.last() {
            Some(DecodeFrame::Seq {
                entries_,
                comma_done_,
            }) => Some((*entries_, *comma_done_)),
            _ => None,
        }
    }

    /// 按 `kind` 启动一个元素叶子解码（`Unit` 走跨 feed 的 `null` 字面量）。
    fn start_element_leaf_(&mut self, kind: TokenKind) {
        match kind {
            TokenKind::U64 => {
                self.state_.leaf_context_ = LeafContext::U64Value;
                self.state_.pending_leaf_ = Some(PendingLeaf::U64(U64Decoder::new()));
            }
            TokenKind::String => {
                self.state_.leaf_context_ = LeafContext::StringValue;
                self.state_.pending_leaf_ = Some(PendingLeaf::Str(StrDecoder::new()));
            }
            TokenKind::Unit => {
                self.state_.null_pos_ = Some(0usize);
            }
        }
    }

    /// 跳过 JSON 空白；窗口耗尽返回 true（调用方应返回 Progress）。
    fn skip_ws_(&self, rx: &[u8], read: &mut usize) -> bool {
        while *read < rx.len() && is_json_ws_(rx[*read]) {
            *read += 1usize;
        }
        *read == rx.len()
    }

    /// 若当前动作是 seq 的元素且已有元素，消费必要的逗号。
    ///
    /// 返回 `Ok(true)` 表示窗口耗尽、调用方应返回 `Progress`。
    fn take_comma_(&mut self, rx: &[u8], read: &mut usize) -> Result<bool, ProbeError> {
        let Some((entries, comma_done)) = self.seq_state_() else {
            return Ok(false);
        };
        if entries == 0usize || comma_done {
            return Ok(false);
        }
        if self.skip_ws_(rx, read) {
            return Ok(true);
        }
        if rx[*read] != b',' {
            return Err(self.syntax_(*read));
        }
        *read += 1usize;
        if let Some(DecodeFrame::Seq { comma_done_, .. }) = self.state_.stack_.last_mut() {
            *comma_done_ = true;
        }
        Ok(false)
    }
}

impl<P: TrMessageDecoder> TrDecodeMachine for JsonMessageDecoder<'_, P> {
    type Error = ProbeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        loop {
            // 1) 活跃叶子（字符串 / 数字）：状态在解码器内部，可跨 feed 续解。
            if self.state_.pending_leaf_.is_some() {
                let status = {
                    let leaf = self
                        .state_
                        .pending_leaf_
                        .as_mut()
                        .expect("pending leaf 存在");
                    leaf.feed_(&rx[read..])
                };
                match status {
                    Ok(DecodeMachineStatus::Progress {
                        read: leaf_read,
                        needed,
                    }) => {
                        read += leaf_read;
                        return Ok(self.progress_(read, needed));
                    }
                    Ok(DecodeMachineStatus::Success {
                        read: leaf_read, ..
                    }) => {
                        read += leaf_read;
                        let leaf = self.state_.pending_leaf_.take().expect("pending leaf 存在");
                        let output = match leaf.take_output_() {
                            Ok(output) => output,
                            Err(leaf) => {
                                self.state_.pending_leaf_ = Some(leaf);
                                return Err(self.syntax_(read));
                            }
                        };
                        match self.state_.leaf_context_ {
                            LeafContext::FieldName => {
                                let LeafOutput::Str(name) = output else {
                                    return Err(self.syntax_(read));
                                };
                                self.consume_key_();
                                self.emit_(TokenEvent::FieldKey(FieldKey::Name(&name)), read)?;
                                self.state_.colon_pending_ = true;
                                self.state_.field_comma_done_ = false;
                            }
                            LeafContext::VariantName => {
                                let LeafOutput::Str(name) = output else {
                                    return Err(self.syntax_(read));
                                };
                                self.consume_element_();
                                self.emit_(TokenEvent::VariantName(&name), read)?;
                                self.clear_seq_comma_();
                            }
                            LeafContext::StringValue => {
                                let LeafOutput::Str(value) = output else {
                                    return Err(self.syntax_(read));
                                };
                                self.consume_element_();
                                self.emit_(
                                    TokenEvent::Value {
                                        kind: TokenKind::String,
                                        value: Value::String(value),
                                    },
                                    read,
                                )?;
                                self.clear_seq_comma_();
                            }
                            LeafContext::U64Value => {
                                let LeafOutput::U64(value) = output else {
                                    return Err(self.syntax_(read));
                                };
                                self.consume_element_();
                                self.emit_(
                                    TokenEvent::Value {
                                        kind: TokenKind::U64,
                                        value: Value::U64(value),
                                    },
                                    read,
                                )?;
                                self.clear_seq_comma_();
                            }
                        }
                        continue;
                    }
                    Err(err) => {
                        let leaf_read = err.read();
                        return Err(ProbeError::new_(
                            ErrorKind::Json(err.kind()),
                            read + leaf_read,
                            self.state_.total_ + read + leaf_read,
                        ));
                    }
                }
            }
            // 2) `null` 字面量（跨 feed 逐字节匹配）。
            if let Some(pos) = self.state_.null_pos_ {
                let literal = b"null";
                let mut pos = pos;
                while pos < literal.len() && read < rx.len() {
                    if rx[read] != literal[pos] {
                        return Err(self.syntax_(read));
                    }
                    read += 1usize;
                    pos += 1usize;
                }
                if pos < literal.len() {
                    self.state_.null_pos_ = Some(pos);
                    return Ok(self.progress_(read, 1usize));
                }
                self.state_.null_pos_ = None;
                self.consume_element_();
                self.emit_(
                    TokenEvent::Value {
                        kind: TokenKind::Unit,
                        value: Value::Null,
                    },
                    read,
                )?;
                self.clear_seq_comma_();
                continue;
            }
            // 3) 字段名后待消费的冒号。
            if self.state_.colon_pending_ {
                if self.skip_ws_(rx, &mut read) {
                    return Ok(self.progress_(read, 1usize));
                }
                if rx[read] != b':' {
                    return Err(self.syntax_(read));
                }
                read += 1usize;
                self.state_.colon_pending_ = false;
                continue;
            }
            // 4) 动作派发。
            match self.action_ {
                DecodeAction::NeedStructBegin { .. } => {
                    if self.take_comma_(rx, &mut read)? {
                        return Ok(self.progress_(read, 1usize));
                    }
                    if self.skip_ws_(rx, &mut read) {
                        return Ok(self.progress_(read, 1usize));
                    }
                    if rx[read] != b'{' {
                        return Err(self.syntax_(read));
                    }
                    read += 1usize;
                    self.consume_element_();
                    self.clear_seq_comma_();
                    self.state_
                        .stack_
                        .push(DecodeFrame::Struct { entries_: 0usize });
                    self.emit_(TokenEvent::StructBegin { count: None }, read)?;
                    self.state_.field_comma_done_ = false;
                }
                DecodeAction::NeedSeqBegin => {
                    if self.take_comma_(rx, &mut read)? {
                        return Ok(self.progress_(read, 1usize));
                    }
                    if self.skip_ws_(rx, &mut read) {
                        return Ok(self.progress_(read, 1usize));
                    }
                    if rx[read] != b'[' {
                        return Err(self.syntax_(read));
                    }
                    read += 1usize;
                    self.consume_element_();
                    self.clear_seq_comma_();
                    self.state_.stack_.push(DecodeFrame::Seq {
                        entries_: 0usize,
                        comma_done_: false,
                    });
                    self.emit_(TokenEvent::SeqBegin { count: None }, read)?;
                    self.state_.field_comma_done_ = false;
                }
                DecodeAction::NeedVariantTag { .. } => {
                    if self.take_comma_(rx, &mut read)? {
                        return Ok(self.progress_(read, 1usize));
                    }
                    if self.skip_ws_(rx, &mut read) {
                        return Ok(self.progress_(read, 1usize));
                    }
                    if rx[read] != b'"' {
                        return Err(self.syntax_(read));
                    }
                    self.state_.leaf_context_ = LeafContext::VariantName;
                    self.state_.pending_leaf_ = Some(PendingLeaf::Str(StrDecoder::new()));
                }
                DecodeAction::NeedFieldOrEnd => {
                    if self.skip_ws_(rx, &mut read) {
                        return Ok(self.progress_(read, 1usize));
                    }
                    if self.state_.field_comma_done_ {
                        if rx[read] != b'"' {
                            return Err(self.syntax_(read));
                        }
                        self.state_.leaf_context_ = LeafContext::FieldName;
                        self.state_.pending_leaf_ = Some(PendingLeaf::Str(StrDecoder::new()));
                        continue;
                    }
                    let entries = match self.state_.stack_.last() {
                        Some(DecodeFrame::Struct { entries_ }) => *entries_,
                        _ => return Err(self.syntax_(read)),
                    };
                    match (rx[read], entries) {
                        (b'}', _) => {
                            read += 1usize;
                            let Some(DecodeFrame::Struct { .. }) = self.state_.stack_.pop() else {
                                return Err(self.syntax_(read));
                            };
                            self.emit_(TokenEvent::StructEnd, read)?;
                            self.state_.field_comma_done_ = false;
                        }
                        (b'"', 0usize) => {
                            self.state_.leaf_context_ = LeafContext::FieldName;
                            self.state_.pending_leaf_ = Some(PendingLeaf::Str(StrDecoder::new()));
                        }
                        (b',', entries) if entries > 0usize => {
                            read += 1usize;
                            self.state_.field_comma_done_ = true;
                        }
                        _ => return Err(self.syntax_(read)),
                    }
                }
                DecodeAction::NeedValue { kind } => {
                    if self.take_comma_(rx, &mut read)? {
                        return Ok(self.progress_(read, 1usize));
                    }
                    if self.skip_ws_(rx, &mut read) {
                        return Ok(self.progress_(read, 1usize));
                    }
                    self.start_element_leaf_(kind);
                }
                DecodeAction::NeedElemOrEnd { kind } => {
                    // 未知长度序列：peek 决定「元素 or 结束」，全部状态可跨 feed。
                    if self.skip_ws_(rx, &mut read) {
                        return Ok(self.progress_(read, 1usize));
                    }
                    let Some((entries, comma_done)) = self.seq_state_() else {
                        return Err(self.syntax_(read));
                    };
                    if comma_done {
                        // 逗号已消费：必须跟元素；`]` 是尾逗号（非法）。
                        if rx[read] == b']' {
                            return Err(self.syntax_(read));
                        }
                        self.start_element_leaf_(kind);
                    } else {
                        match rx[read] {
                            b']' => {
                                read += 1usize;
                                let Some(DecodeFrame::Seq { .. }) = self.state_.stack_.pop() else {
                                    return Err(self.syntax_(read));
                                };
                                self.emit_(TokenEvent::SeqEnd, read)?;
                            }
                            b',' if entries > 0usize => {
                                read += 1usize;
                                if let Some(DecodeFrame::Seq { comma_done_, .. }) =
                                    self.state_.stack_.last_mut()
                                {
                                    *comma_done_ = true;
                                }
                            }
                            0x00u8..=0xffu8 if entries == 0usize => {
                                self.start_element_leaf_(kind);
                            }
                            _ => return Err(self.syntax_(read)),
                        }
                    }
                }
                DecodeAction::NeedSeqEnd => {
                    if self.skip_ws_(rx, &mut read) {
                        return Ok(self.progress_(read, 1usize));
                    }
                    if rx[read] == b',' {
                        // 逗号后还有元素：union/array 元素超量。
                        return Err(self.syntax_(read));
                    }
                    if rx[read] != b']' {
                        return Err(self.syntax_(read));
                    }
                    read += 1usize;
                    let Some(DecodeFrame::Seq { .. }) = self.state_.stack_.pop() else {
                        return Err(self.syntax_(read));
                    };
                    self.emit_(TokenEvent::SeqEnd, read)?;
                    self.state_.field_comma_done_ = false;
                }
                DecodeAction::NeedStructEnd => {
                    if self.skip_ws_(rx, &mut read) {
                        return Ok(self.progress_(read, 1usize));
                    }
                    if rx[read] != b'}' {
                        return Err(self.syntax_(read));
                    }
                    read += 1usize;
                    let Some(DecodeFrame::Struct { .. }) = self.state_.stack_.pop() else {
                        return Err(self.syntax_(read));
                    };
                    self.emit_(TokenEvent::StructEnd, read)?;
                    self.state_.field_comma_done_ = false;
                }
                DecodeAction::Done => {
                    self.state_.total_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.state_.total_,
                    });
                }
            }
        }
    }
}

/// `J` 的解码器：持有 `JParser`，把 JSON token 层与 parser 组装成产品机。
struct JDecoder {
    parser_: JParser,
    state_: JsonDecodeState,
}

impl JDecoder {
    fn new_() -> Self {
        JDecoder {
            parser_: JParser::new_(),
            state_: JsonDecodeState::new_(),
        }
    }
}

impl TrDecoder<J> for JDecoder {
    type Error = ProbeError;
    type Machine<'a> = JsonMessageDecoder<'a, JParser>;
    type Output = J;

    fn machine(&mut self) -> Self::Machine<'_> {
        let action = self.parser_.start();
        JsonMessageDecoder {
            parser_: &mut self.parser_,
            state_: &mut self.state_,
            action_: action,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        let JDecoder { parser_, state_ } = self;
        match parser_.finish() {
            Ok(j) => Ok(j),
            Err(parser_) => Err(JDecoder { parser_, state_ }),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// JSON 编码 token 层
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// JSON 编码容器帧：记录已写出的字段/元素个数，用于逗号决策。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeFrame {
    Struct { entries_: usize },
    Seq { entries_: usize },
}

/// JSON 编码 token 层状态：活跃动作字节 + 容器栈 + 累计写出量。
struct JsonEncodeState {
    active_: Option<(Vec<u8>, usize, EncodeAck)>,
    stack_: Vec<EncodeFrame>,
    total_: usize,
}

impl JsonEncodeState {
    fn new_() -> Self {
        JsonEncodeState {
            active_: None,
            stack_: Vec::new(),
            total_: 0usize,
        }
    }
}

/// 把字符串按 JSON 规则写入 `out`（`"`、`\` 与 <0x20 控制字符转义）。
///
/// 只处理字节级转义；UTF-8 多字节序列原样透传（输入本身是合法 `str`）。
fn write_json_string_(out: &mut Vec<u8>, value: &str) {
    const HEX: &[u8; 16usize] = b"0123456789abcdef";
    out.push(b'"');
    for byte in value.bytes() {
        match byte {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08u8 => out.extend_from_slice(b"\\b"),
            0x0cu8 => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x00u8..=0x1fu8 => {
                out.extend_from_slice(b"\\u00");
                out.push(HEX[(byte >> 4u8) as usize]);
                out.push(HEX[(byte & 0x0fu8) as usize]);
            }
            _ => out.push(byte),
        }
    }
    out.push(b'"');
}

/// 把叶子值按 JSON 规则写入 `out`。
fn write_value_bytes_(out: &mut Vec<u8>, kind: TokenKind, value: ValueRef<'_>) {
    match (kind, value) {
        (TokenKind::U64, ValueRef::U64(value)) => {
            out.extend_from_slice(value.to_string().as_bytes())
        }
        (TokenKind::String, ValueRef::String(value)) => write_json_string_(out, value),
        (TokenKind::Unit, ValueRef::Null) => out.extend_from_slice(b"null"),
        _ => unreachable!("kind 与 value 不一致"),
    }
}

/// 泛型化的 JSON 编码产品机：generator 引用 + 动作字节 + 容器栈。
struct JsonMessageEncoder<'a, 'v, G: TrMessageEncoder<'v>> {
    generator_: &'a mut G,
    state_: &'a mut JsonEncodeState,
    /// 标记 `'v`：动作携带的 `ValueRef<'v>` 生命周期只体现在 generator 上。
    marker_: core::marker::PhantomData<&'v ()>,
}

impl<'v, G: TrMessageEncoder<'v>> JsonMessageEncoder<'_, 'v, G> {
    /// 父容器是已有元素的 seq 时需要前导逗号（子容器 / 元素）。
    fn leading_comma_(&self) -> bool {
        matches!(
            self.state_.stack_.last(),
            Some(EncodeFrame::Seq { entries_ }) if *entries_ > 0usize
        )
    }

    /// 当前 struct 已有字段时需要前导逗号（字段头）。
    fn field_comma_(&self) -> bool {
        matches!(
            self.state_.stack_.last(),
            Some(EncodeFrame::Struct { entries_ }) if *entries_ > 0usize
        )
    }

    /// 压入容器帧；若父帧是 seq，则本容器是父 seq 的一个元素。
    fn push_frame_(&mut self, frame: EncodeFrame) {
        if let Some(EncodeFrame::Seq { entries_ }) = self.state_.stack_.last_mut() {
            *entries_ += 1usize;
        }
        self.state_.stack_.push(frame);
    }

    /// 根据 ack 推进 token 层容器栈（与 generator 的 cursor 无关）。
    fn ack_state_(&mut self, ack: EncodeAck) {
        match ack {
            EncodeAck::StructEnd | EncodeAck::SeqEnd => {
                self.state_.stack_.pop();
            }
            EncodeAck::FieldBegin | EncodeAck::Field => {
                if let Some(EncodeFrame::Struct { entries_ }) = self.state_.stack_.last_mut() {
                    *entries_ += 1usize;
                }
            }
            EncodeAck::Value | EncodeAck::VariantTag => {
                if let Some(EncodeFrame::Seq { entries_ }) = self.state_.stack_.last_mut() {
                    *entries_ += 1usize;
                }
            }
            EncodeAck::StructBegin | EncodeAck::SeqBegin | EncodeAck::FieldEnd => {}
        }
    }

    /// 把一个动作物化为 JSON 字节。
    ///
    /// 动作序列本身由 generator 逐条产生（无预生成计划）；这里只是把**当前
    /// 这一个**动作的字节完整拼好，再用 `pos` 跨 feed/窗口续写，因此 1 字节
    /// 输出窗口同样由产品机切分。
    fn materialize_(&mut self, action: EncodeAction<'v>) -> (Vec<u8>, EncodeAck) {
        let mut out = Vec::new();
        match action {
            EncodeAction::WriteStructBegin { .. } => {
                if self.leading_comma_() {
                    out.push(b',');
                }
                out.push(b'{');
                self.push_frame_(EncodeFrame::Struct { entries_: 0usize });
                (out, EncodeAck::StructBegin)
            }
            EncodeAction::WriteStructEnd => {
                out.push(b'}');
                (out, EncodeAck::StructEnd)
            }
            EncodeAction::WriteSeqBegin { .. } => {
                if self.leading_comma_() {
                    out.push(b',');
                }
                out.push(b'[');
                self.push_frame_(EncodeFrame::Seq { entries_: 0usize });
                (out, EncodeAck::SeqBegin)
            }
            EncodeAction::WriteSeqEnd => {
                out.push(b']');
                (out, EncodeAck::SeqEnd)
            }
            EncodeAction::WriteVariantTag { name, .. } => {
                if self.leading_comma_() {
                    out.push(b',');
                }
                write_json_string_(&mut out, name);
                (out, EncodeAck::VariantTag)
            }
            EncodeAction::WriteFieldBegin { field, .. } => {
                if self.field_comma_() {
                    out.push(b',');
                }
                write_json_string_(&mut out, field.name_);
                out.push(b':');
                (out, EncodeAck::FieldBegin)
            }
            EncodeAction::WriteFieldEnd => (Vec::new(), EncodeAck::FieldEnd),
            EncodeAction::WriteField {
                field, kind, value, ..
            } => {
                if self.field_comma_() {
                    out.push(b',');
                }
                write_json_string_(&mut out, field.name_);
                out.push(b':');
                write_value_bytes_(&mut out, kind, value);
                (out, EncodeAck::Field)
            }
            EncodeAction::WriteValue { kind, value } => {
                if self.leading_comma_() {
                    out.push(b',');
                }
                write_value_bytes_(&mut out, kind, value);
                (out, EncodeAck::Value)
            }
            EncodeAction::Done => unreachable!("Done 不创建 writer"),
        }
    }
}

impl<'v, G: TrMessageEncoder<'v>> TrEncodeMachine for JsonMessageEncoder<'_, 'v, G> {
    // JSON 编码侧没有失败路径（字符串转义总是可完成），保留 json_denco 的
    // 错误类型仅为满足 trait 契约。
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let mut written = 0usize;
        loop {
            if self.state_.active_.is_some() {
                let (done, needed) = {
                    let (bytes, pos, _ack) = self.state_.active_.as_mut().expect("active 存在");
                    let take = (bytes.len() - *pos).min(tx.len() - written);
                    tx[written..written + take].copy_from_slice(&bytes[*pos..*pos + take]);
                    *pos += take;
                    written += take;
                    (*pos == bytes.len(), bytes.len() - *pos)
                };
                if done {
                    let (_, _, ack) = self.state_.active_.take().expect("active 存在");
                    self.generator_.ack(ack);
                    self.ack_state_(ack);
                    continue;
                }
                self.state_.total_ += written;
                return Ok(EncodeMachineStatus::Progress {
                    written,
                    needed: if needed == 0usize { 1usize } else { needed },
                });
            }
            match self.generator_.next() {
                EncodeAction::Done => {
                    self.state_.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: self.state_.total_,
                    });
                }
                action => {
                    let (bytes, ack) = self.materialize_(action);
                    self.state_.active_ = Some((bytes, 0usize, ack));
                }
            }
        }
    }
}

/// `J` 的编码器：持有 `JGen`，把 JSON token 层与 generator 组装成产品机。
struct JEncoder<'v> {
    generator_: JGen<'v>,
    state_: JsonEncodeState,
}

impl<'v> JEncoder<'v> {
    fn new_(value: &'v J) -> Self {
        JEncoder {
            generator_: JGen::new_(value),
            state_: JsonEncodeState::new_(),
        }
    }
}

impl<'v> TrEncoder<J> for JEncoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a>
        = JsonMessageEncoder<'a, 'v, JGen<'v>>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonMessageEncoder {
            generator_: &mut self.generator_,
            state_: &mut self.state_,
            marker_: core::marker::PhantomData,
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动（与 pg_probe 相同：窗口消费、total 累加、错误 rebase）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Debug)]
enum DriveError<TyMachineErr, TyIoErr> {
    Machine(TyMachineErr),
    Io(TyIoErr),
    Contract,
}

impl<TyMachineErr, TyIoErr> fmt::Display for DriveError<TyMachineErr, TyIoErr>
where
    TyMachineErr: fmt::Display,
    TyIoErr: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Machine(err) => write!(f, "状态机错误：{err}"),
            Self::Io(err) => write!(f, "设备错误：{err}"),
            Self::Contract => f.write_str("状态机违反了窗口消费契约"),
        }
    }
}

fn decode_sync_impl_<D, T, R>(
    mut decoder: D,
    reader: &mut R,
) -> Result<D::Output, DriveError<D::Error, std::io::Error>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: std::io::BufRead,
{
    let mut machine = decoder.machine();
    let outcome = loop {
        let window = reader.fill_buf().map_err(DriveError::Io)?;
        let window_len = window.len();
        if window_len == 0usize {
            break Err(DriveError::Contract);
        }
        match machine.feed(window) {
            Ok(st) => {
                let read = st.read_count();
                if read > window_len {
                    break Err(DriveError::Contract);
                }
                reader.consume(read);
                if matches!(st, DecodeMachineStatus::Success { .. }) {
                    break Ok(());
                }
                if read == 0usize {
                    break Err(DriveError::Contract);
                }
            }
            Err(err) => {
                let read = err.read();
                if read > window_len {
                    break Err(DriveError::Contract);
                }
                reader.consume(read);
                break Err(DriveError::Machine(err));
            }
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriveError::Contract),
        Err(err) => Err(err),
    }
}

async fn decode_async_impl_<D, T, R, C>(
    mut decoder: D,
    reader: &mut R,
    cancel: C,
) -> Result<D::Output, DriveError<D::Error, <R as TrBuffTryRead<u8>>::Err>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
{
    let mut machine = decoder.machine();
    let mut st = machine.status().map_err(DriveError::Machine)?;
    let outcome = 'drive: loop {
        if matches!(st, DecodeMachineStatus::Success { .. }) {
            break Ok(());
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
                            break 'drive Err(DriveError::Contract);
                        }
                        let _ = manual.commit(read);
                        fed += piece_len;
                        consumed += read;
                        if !matches!(st, DecodeMachineStatus::Progress { .. }) {
                            break;
                        }
                    }
                    Err(err) => {
                        let read = err.read();
                        if read > piece_len {
                            let _ = manual.commit(0usize);
                            break 'drive Err(DriveError::Contract);
                        }
                        let _ = manual.commit(read);
                        break 'drive Err(DriveError::Machine(err));
                    }
                }
            }
            if fed > 0usize
                && consumed == 0usize
                && matches!(st, DecodeMachineStatus::Progress { .. })
            {
                break 'drive Err(DriveError::Contract);
            }
        }
        if let Some(err) = x.pick_right()
            && err.err_tag().should_terminate()
            && matches!(st, DecodeMachineStatus::Progress { .. })
        {
            break 'drive Err(DriveError::Io(err));
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriveError::Contract),
        Err(err) => Err(err),
    }
}

fn encode_sync_impl_<E, T, W>(
    encoder: &mut E,
    writer: &mut W,
) -> Result<usize, DriveError<E::Error, std::io::Error>>
where
    E: TrEncoder<T>,
    T: ?Sized,
    W: std::io::Write,
{
    let mut machine = encoder.machine();
    let mut buff = [0u8; 64usize];
    let mut pending = 0usize;
    loop {
        match machine.feed(&mut buff[pending..]) {
            Ok(EncodeMachineStatus::Progress { written, needed: _ }) => {
                pending += written;
                if pending == buff.len() {
                    writer.write_all(&buff[..pending]).map_err(DriveError::Io)?;
                    pending = 0usize;
                }
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
                pending += written;
                writer.write_all(&buff[..pending]).map_err(DriveError::Io)?;
                return Ok(sum);
            }
            Err(err) => {
                let written = err.written();
                if pending + written > buff.len() {
                    return Err(DriveError::Contract);
                }
                pending += written;
                writer.write_all(&buff[..pending]).map_err(DriveError::Io)?;
                return Err(DriveError::Machine(err));
            }
        }
    }
}

async fn encode_async_impl_<E, T, W, C>(
    encoder: &mut E,
    writer: &mut W,
    cancel: C,
) -> Result<usize, DriveError<E::Error, <W as TrBuffTryWrite<u8>>::Err>>
where
    E: TrEncoder<T>,
    T: ?Sized,
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
{
    let mut machine = encoder.machine();
    let mut st = machine.status().map_err(DriveError::Machine)?;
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
                    // 沿用 pg_probe 的异步编码写入方式：输出缓冲是
                    // `MaybeUninit<u8>`，状态机按「写入后立即提交有效前缀」的契约
                    // 填充；该 unsafe 块来自基线 driver，不是 P4 新增。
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
                        Err(err) => {
                            let written = err.written();
                            if written > buff.len() {
                                let _ = unsafe { buff.commit_unchecked(0usize) };
                                return Err(DriveError::Contract);
                            }
                            let _ = unsafe { buff.commit_unchecked(written) };
                            return Err(DriveError::Machine(err));
                        }
                    }
                }
            }
            if let Some(err) = x.pick_right()
                && err.err_tag().should_terminate()
            {
                return Err(DriveError::Io(err));
            }
        }
        if let Some(consumed) = st.total_consumed() {
            return Ok(consumed);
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
// 字节级辅助：编码 / 解码入口
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 同步编码（64 字节切片缓冲汇聚到 `Vec`）。
fn encode_sync_bytes_(sample: &J) -> Result<Vec<u8>, String> {
    let mut encoder = JEncoder::new_(sample);
    let mut out = Vec::new();
    encode_sync_impl_(&mut encoder, &mut out).map_err(|err| format!("同步编码失败：{err}"))?;
    Ok(out)
}

/// 真实异步编码（1 字节 demand 的 `SliceBuffWrite`）。
fn encode_async_bytes_(sample: &J) -> Result<Vec<u8>, String> {
    let mut encoder = JEncoder::new_(sample);
    let mut buf = [0u8; 512usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(encode_async_impl_(
        &mut encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))
    .map_err(|err| format!("异步编码失败：{err}"))?;
    Ok(buf[..sum].to_vec())
}

/// 同步编码（显式 1 字节输出窗口；验证 encode token 层跨 feed 续写）。
fn encode_sync_bytes_1b_(sample: &J) -> Result<Vec<u8>, String> {
    let mut encoder = JEncoder::new_(sample);
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    let mut tx = [0u8; 1usize];
    loop {
        match machine.feed(&mut tx) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                out.extend_from_slice(&tx[..written]);
            }
            Ok(EncodeMachineStatus::Success { written, .. }) => {
                out.extend_from_slice(&tx[..written]);
                return Ok(out);
            }
            Err(err) => return Err(format!("1 字节窗口同步编码失败：{err}")),
        }
    }
}

/// 同步解码（容量 1 的 `BufReader`，即 1 字节窗口）。
fn decode_sync_bytes_(bytes: &[u8]) -> Result<J, DriveError<ProbeError, std::io::Error>> {
    let mut reader = std::io::BufReader::with_capacity(1usize, bytes);
    decode_sync_impl_(JDecoder::new_(), &mut reader)
}

/// 真实异步解码（1 字节 demand 的 `SliceBuffRead`）。
fn decode_async_bytes_(bytes: &[u8]) -> Result<J, String> {
    let mut reader = SliceBuffRead::new(bytes);
    match block_on_(decode_async_impl_(
        JDecoder::new_(),
        &mut reader,
        NonCancellableToken::new(),
    )) {
        Ok(sample) => Ok(sample),
        Err(DriveError::Machine(err)) => Err(format!("异步解码失败：{err}")),
        Err(other) => Err(format!("异步解码出现设备/契约错误：{other:?}")),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 校验场景（P4 验证）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 校验单个样本的编码/解码往返。
///
/// Verify one sample: sync and async encoders must agree, and both decoders
/// must reproduce the input through one-byte windows.
///
/// - 手段：普通同步、显式 1 字节输出窗口、真实异步各编一次；再用 1 字节
///   窗口的同步 `BufReader` 与 1 字节 demand 的异步 driver 解同步编码结果。
/// - 判断：三套编码字节完全相同；两个解码结果都等于输入。
/// - 返回：同步编码的字节长度。
fn verify_sample_(sample: &J) -> Result<usize, String> {
    let sync_bytes = encode_sync_bytes_(sample)?;
    let one_byte_bytes = encode_sync_bytes_1b_(sample)?;
    let async_bytes = encode_async_bytes_(sample)?;
    if sync_bytes != one_byte_bytes {
        return Err(String::from("普通/1 字节窗口同步编码字节不同"));
    }
    if sync_bytes != async_bytes {
        return Err(String::from("同步/异步编码字节不同"));
    }
    let sync_out =
        decode_sync_bytes_(&sync_bytes).map_err(|err| format!("1 字节窗口同步解码失败：{err}"))?;
    if sync_out != *sample {
        return Err(String::from("同步解码结果与输入不同"));
    }
    let async_out = decode_async_bytes_(&sync_bytes)?;
    if async_out != *sample {
        return Err(String::from("异步解码结果与输入不同"));
    }
    Ok(sync_bytes.len())
}

/// 13 个样本的期望 compact JSON wire（顺序与 `main()` 中样本一致）。
fn expected_wires_() -> Vec<&'static [u8]> {
    vec![
        br#"{"id":1,"kind":["Unit",null],"nums":[],"labels":[]}"#,
        br#"{"id":2,"kind":["Num",7],"nums":[],"labels":[]}"#,
        br#"{"id":3,"kind":["Text","hi"],"nums":[],"labels":[]}"#,
        br#"{"id":4,"kind":["Pair",[7,"x"]],"nums":[],"labels":[]}"#,
        br#"{"id":5,"kind":["Record",{"code":9,"name":"n"}],"nums":[],"labels":[]}"#,
        br#"{"id":0,"kind":["Num",0],"nums":[],"labels":[]}"#,
        br#"{"id":6,"kind":["Text",""],"nums":[],"labels":[]}"#,
        br#"{"id":7,"kind":["Text","a\"b\\c\n"],"nums":[],"labels":[]}"#,
        br#"{"id":8,"kind":["Unit",null],"nums":[0],"labels":[]}"#,
        br#"{"id":9,"kind":["Num",1],"nums":[1,2,3],"labels":[]}"#,
        br#"{"id":10,"kind":["Text","x"],"nums":[],"labels":["","a"]}"#,
        br#"{"id":11,"kind":["Unit",null],"nums":[],"labels":["l0","l1","l2","l3","l4","l5","l6","l7","l8","l9","l10","l11","l12","l13","l14","l15"]}"#,
        br#"{"id":12,"kind":["Record",{"code":9,"name":"n"}],"nums":[7,8],"labels":["p","q"]}"#,
    ]
}

/// 校验 wire 形状（13 个样本逐字节断言）。
///
/// Verify the wire shape byte-for-byte for thirteen samples.
///
/// - 手段：对每个样本做同步/异步编码，与手写的 compact JSON 期望序列比较。
/// - 判断：逐字节相等；覆盖 `["VariantName", payload]` 的 2 元数组布局、
///   unit `null`、newtype 数字/字符串、tuple 内层数组、struct variant 内层
///   对象、空字符串/0 值、`"`/`\`/换行的字符串转义，以及未知长度数组
///   `"nums":[...]` / `"labels":[...]` 的空与非空（含 16 元素）形态。
fn check_wire_shape_(samples: &[J]) -> Result<(), String> {
    let expected = expected_wires_();
    if samples.len() != expected.len() {
        return Err(format!(
            "样本数与期望 wire 数不一致：{} vs {}",
            samples.len(),
            expected.len()
        ));
    }
    for (index, (sample, expected)) in samples.iter().zip(expected.iter()).enumerate() {
        let actual = encode_sync_bytes_(sample)?;
        if actual != *expected {
            return Err(format!(
                "样本 {index} 同步 wire 不符：实际 {:?}，期望 {:?}",
                String::from_utf8_lossy(&actual),
                String::from_utf8_lossy(expected)
            ));
        }
        // 真实异步编码（1 字节 demand）同样必须写出相同 wire。
        let async_actual = encode_async_bytes_(sample)?;
        if async_actual != *expected {
            return Err(format!(
                "样本 {index} 异步 wire 不符：实际 {:?}，期望 {:?}",
                String::from_utf8_lossy(&async_actual),
                String::from_utf8_lossy(expected)
            ));
        }
    }
    Ok(())
}

/// 校验一个字节级错误用例：`TrMessageError` 类别与绝对偏移。
///
/// Verify a byte-level error case: message error category and absolute offset.
///
/// - 手段 / Method：用 1 字节窗口同步解码给定字节，读取 `ProbeError`。
///   / Decode the bytes with a one-byte sync window and read `ProbeError`.
/// - 判断 / Criteria：类别为期望的 `ErrorKind::Message(..)`，`sum_` 等于期望
///   绝对偏移（出错前已消费字节数）。
///   / The kind is the expected `TrMessageError` and `sum_` matches the offset.
fn check_message_error_(
    bytes: &[u8],
    expected: TrMessageError,
    expected_sum: usize,
) -> Result<(), String> {
    match decode_sync_bytes_(bytes) {
        Err(DriveError::Machine(err)) => {
            let expected_kind = ErrorKind::Message(expected);
            if err.kind_ != expected_kind {
                return Err(format!(
                    "错误类别不符：期望 {expected_kind:?}，实际 {:?}",
                    err.kind_
                ));
            }
            if err.sum_ != expected_sum {
                return Err(format!(
                    "绝对偏移不符：期望 {expected_sum}，实际 {}",
                    err.sum_
                ));
            }
            Ok(())
        }
        Ok(sample) => Err(format!("期望解析失败，实际成功：{sample:?}")),
        Err(other) => Err(format!("期望解析错误，实际设备/契约错误：{other:?}")),
    }
}

/// 校验一个字节级 JSON token 层错误用例：`JsonDecodeKind` 类别与绝对偏移。
///
/// Verify a byte-level JSON token-layer error: JSON error kind and offset.
///
/// - 手段 / Method：用 1 字节窗口同步解码给定字节，读取 `ProbeError`。
///   / Decode the bytes with a one-byte sync window and read `ProbeError`.
/// - 判断 / Criteria：类别为期望的 `ErrorKind::Json(..)`，`sum_` 等于期望偏移。
///   / The kind is the expected `JsonDecodeKind` and `sum_` matches the offset.
fn check_json_error_(
    bytes: &[u8],
    expected: JsonDecodeKind,
    expected_sum: usize,
) -> Result<(), String> {
    match decode_sync_bytes_(bytes) {
        Err(DriveError::Machine(err)) => {
            let expected_kind = ErrorKind::Json(expected);
            if err.kind_ != expected_kind {
                return Err(format!(
                    "错误类别不符：期望 {expected_kind:?}，实际 {:?}",
                    err.kind_
                ));
            }
            if err.sum_ != expected_sum {
                return Err(format!(
                    "绝对偏移不符：期望 {expected_sum}，实际 {}",
                    err.sum_
                ));
            }
            Ok(())
        }
        Ok(sample) => Err(format!("期望解析失败，实际成功：{sample:?}")),
        Err(other) => Err(format!("期望 token 层错误，实际设备/契约错误：{other:?}")),
    }
}

/// 校验截断字节流走到设备层 `Contract`（窗口契约：EOF 无进展）。
///
/// Verify a truncated stream ends in the device-layer `Contract` error.
///
/// - 手段 / Method：1 字节窗口同步解码截断的 JSON。
///   / Decode truncated JSON through a one-byte sync window.
/// - 判断 / Criteria：返回 `DriveError::Contract`。
///   / The result is `DriveError::Contract`.
fn check_truncated_(bytes: &[u8]) -> Result<(), String> {
    match decode_sync_bytes_(bytes) {
        Err(DriveError::Contract) => Ok(()),
        Ok(sample) => Err(format!("期望截断失败，实际成功：{sample:?}")),
        Err(other) => Err(format!("期望契约错误，实际：{other:?}")),
    }
}

/// 记录一项检查结果并打印 `[ok]` / `[FAIL]`。
fn report_check_(failed: &mut usize, label: &str, outcome: Result<(), String>) {
    match outcome {
        Ok(()) => println!("[ok] {label}"),
        Err(message) => {
            *failed += 1usize;
            println!("[FAIL] {label}：{message}");
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// main：P4 验证
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn main() {
    let mut failed = 0usize;

    println!("J 字段 tag（u32，JSON 忽略）：{J_FIELD_TAGS:?}");
    println!("Kind variant tag（u32，JSON 忽略）：{KIND_TAGS:?}");
    println!("Kind variant 名（JSON wire）：{KIND_VARIANT_NAMES:?}");
    println!("Record 字段 tag（u32，JSON 忽略）：{RECORD_FIELD_TAGS:?}");

    // 1. 13 个样本：原 8 个各带空数组；新增 nums=[0]、nums=[1,2,3]、
    //    labels=["","a"]、labels 16 元素、nums+labels 都非空。
    let samples = [
        J {
            id_: 1u64,
            kind_: Kind::Unit,
            nums_: Vec::new(),
            labels_: Vec::new(),
        },
        J {
            id_: 2u64,
            kind_: Kind::Num(7u64),
            nums_: Vec::new(),
            labels_: Vec::new(),
        },
        J {
            id_: 3u64,
            kind_: Kind::Text(AbsString::from("hi")),
            nums_: Vec::new(),
            labels_: Vec::new(),
        },
        J {
            id_: 4u64,
            kind_: Kind::Pair(7u64, AbsString::from("x")),
            nums_: Vec::new(),
            labels_: Vec::new(),
        },
        J {
            id_: 5u64,
            kind_: Kind::Record {
                code: 9u64,
                name: AbsString::from("n"),
            },
            nums_: Vec::new(),
            labels_: Vec::new(),
        },
        J {
            id_: 0u64,
            kind_: Kind::Num(0u64),
            nums_: Vec::new(),
            labels_: Vec::new(),
        },
        J {
            id_: 6u64,
            kind_: Kind::Text(AbsString::from("")),
            nums_: Vec::new(),
            labels_: Vec::new(),
        },
        J {
            id_: 7u64,
            kind_: Kind::Text(AbsString::from("a\"b\\c\n")),
            nums_: Vec::new(),
            labels_: Vec::new(),
        },
        // nums=[0]
        J {
            id_: 8u64,
            kind_: Kind::Unit,
            nums_: vec![0u64],
            labels_: Vec::new(),
        },
        // nums 多元素
        J {
            id_: 9u64,
            kind_: Kind::Num(1u64),
            nums_: vec![1u64, 2u64, 3u64],
            labels_: Vec::new(),
        },
        // labels 含空字符串
        J {
            id_: 10u64,
            kind_: Kind::Text(AbsString::from("x")),
            nums_: Vec::new(),
            labels_: vec![AbsString::from(""), AbsString::from("a")],
        },
        // labels 16 元素（JSON 无 count 头，但走长元素循环）
        J {
            id_: 11u64,
            kind_: Kind::Unit,
            nums_: Vec::new(),
            labels_: (0u32..16u32)
                .map(|index| AbsString::from(format!("l{index}").as_str()))
                .collect(),
        },
        // nums + labels 都非空
        J {
            id_: 12u64,
            kind_: Kind::Record {
                code: 9u64,
                name: AbsString::from("n"),
            },
            nums_: vec![7u64, 8u64],
            labels_: vec![AbsString::from("p"), AbsString::from("q")],
        },
    ];
    for (index, sample) in samples.iter().enumerate() {
        let label = format!(
            "样本 {index}（{}；nums={} 个，labels={} 个）",
            kind_label_(&sample.kind_),
            sample.nums_.len(),
            sample.labels_.len()
        );
        match verify_sample_(sample) {
            Ok(byte_len) => println!(
                "[ok] {label}：编码 {byte_len} 字节，同步/异步编码一致，\
                 1 字节窗口同步/异步解码往返相等"
            ),
            Err(message) => {
                failed += 1usize;
                println!("[FAIL] {label}：{message}");
            }
        }
    }

    // 2. wire 逐字节断言（同步 + 真实异步编码都验证）。
    report_check_(
        &mut failed,
        "wire 形状（13 个样本 compact JSON 逐字节断言）",
        check_wire_shape_(&samples),
    );

    // 3. 错误用例（1 字节窗口；类别 + 绝对偏移）。
    // 3.1 未知 variant name。
    report_check_(
        &mut failed,
        "错误用例 1（未知 variant name）：UnknownVariant，绝对偏移 22",
        check_message_error_(
            br#"{"id":1,"kind":["Nope",null]}"#,
            TrMessageError::UnknownVariant,
            22usize,
        ),
    );

    // 3.2 union 元素超量：`["Unit",null,1]` 的 payload 后多一个逗号。
    report_check_(
        &mut failed,
        "错误用例 2（union 元素超量）：Json InvalidSyntax，绝对偏移 27",
        check_json_error_(
            br#"{"id":1,"kind":["Unit",null,1]}"#,
            JsonDecodeKind::InvalidSyntax,
            27usize,
        ),
    );

    // 3.3 对象缺字段：只有 id，缺 kind → JSON token 层按 `}` 发 StructEnd，
    //      parser 在 StructEnd 处报 MissingField（字节级可达）。
    report_check_(
        &mut failed,
        "错误用例 3（对象缺 kind）：MissingField，绝对偏移 8",
        check_message_error_(br#"{"id":1}"#, TrMessageError::MissingField, 8usize),
    );

    // 3.4 字段名未知。
    report_check_(
        &mut failed,
        "错误用例 4（字段名未知）：UnknownField，绝对偏移 14",
        check_message_error_(
            br#"{"id":1,"nope":2}"#,
            TrMessageError::UnknownField,
            14usize,
        ),
    );

    // 3.5 payload 类型不符：Num payload 期望数字，得到字符串 → 数字叶子
    //     codec 报 token 层 InvalidSyntax。
    report_check_(
        &mut failed,
        "错误用例 5（Num payload 类型不符）：Json InvalidSyntax，绝对偏移 22",
        check_json_error_(
            br#"{"id":1,"kind":["Num","x"]}"#,
            JsonDecodeKind::InvalidSyntax,
            22usize,
        ),
    );

    // 3.6 截断：缺顶层 `}` → EOF → 设备层 Contract。
    report_check_(
        &mut failed,
        "错误用例 6（截断）：设备层 Contract",
        check_truncated_(br#"{"id":1,"kind":["Unit",null]"#),
    );

    // 3.7 对象字段间缺逗号。
    report_check_(
        &mut failed,
        "错误用例 7（字段间缺逗号）：Json InvalidSyntax，绝对偏移 7",
        check_json_error_(
            br#"{"id":1"kind":["Unit",null]}"#,
            JsonDecodeKind::InvalidSyntax,
            7usize,
        ),
    );

    // 3.8 未知长度数组尾逗号 `[1,]` → InvalidSyntax（`]` 位置）。
    report_check_(
        &mut failed,
        "错误用例 8（nums 尾逗号）：Json InvalidSyntax，绝对偏移 39",
        check_json_error_(
            br#"{"id":1,"kind":["Unit",null],"nums":[1,],"labels":[]}"#,
            JsonDecodeKind::InvalidSyntax,
            39usize,
        ),
    );

    // 3.9 未知长度数组截断 `[1,2` → EOF → 设备层 Contract。
    report_check_(
        &mut failed,
        "错误用例 9（nums 截断）：设备层 Contract",
        check_truncated_(br#"{"id":1,"kind":["Unit",null],"nums":[1,2"#),
    );

    // 3.10 nums 元素类型不符（数字位置出现字符串）→ 数字叶子 codec 报
    //      InvalidSyntax（`"x"` 起点位置）。
    report_check_(
        &mut failed,
        "错误用例 10（nums 元素类型不符）：Json InvalidSyntax，绝对偏移 39",
        check_json_error_(
            br#"{"id":1,"kind":["Unit",null],"nums":[1,"x"],"labels":[]}"#,
            JsonDecodeKind::InvalidSyntax,
            39usize,
        ),
    );

    if failed == 0usize {
        println!("pg probe P4 json enum + NeedElemOrEnd ok");
    } else {
        println!("[FAIL] 共 {failed} 项未通过");
        std::process::exit(1);
    }
}
