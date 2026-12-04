//! P3 探针：真实 MP 字节层上的 A 风格 parser/generator 组合（嵌套 + mixed TagWidth）。
//!
//! 本探针在 P2（enum）的基础上补齐嵌套用户类型与 mixed TagWidth：
//!
//! - 类型图：`Sample(u16) -> Kind(u32) -> Inner(u32) / InnerKind(u32)`；
//!   `Kind::Nested` 的 payload 是 map(1) 包嵌套 struct，`Kind::Deep` 的 payload
//!   是另一个 enum（enum-in-enum 两层 union）；
//! - 复合层仍是「每类型一个真实状态机 + 静态子机组合」：父机以 `Option<子机>`
//!   持有子机，子机 `Done` 时父机拦截、`finish()` 取 Output 后继续自己的收尾，
//!   **Done 不上抛给产品机**（三层链：InnerKind Done → Kind → Sample）；
//! - 宽度只随动作/容器帧传递：Sample 字段 u16，Kind/Inner/InnerKind 全部 u32，
//!   token 层不猜宽度；宽度错配在 marker 处报 `InvalidTag` 并给绝对偏移；
//! - 无预生成动作计划；1 字节窗口下同步 `BufReader` 与真实异步 `abs_buff`
//!   共用同一泛型产品机类型。
//!
//! P3 范围外（后续阶段）：JSON enum（P4）。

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
use mp_denco::{
    MpDecodeError, MpDecodeKind, MpEncodeError, MpEncodeKind,
    de::{BytesDecoder, StrDecoder, U64Decoder},
    en::{BytesEncoder, StrEncoder, U64Encoder},
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用户类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// P2 的用户类型：一个 struct（含字段级 Vec）+ 最后一个 enum 字段。
///
/// 字段顺序固定为 `id, title, payload, tags, blobs, kind`，struct 字段 tag 为
/// u16（MP MapTag 布局），`Kind` 的 variant/字段 tag 为 u32。私有 struct 字段
/// 遵循仓库「私有 struct 字段以 `_` 结尾」约定。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sample {
    id_: u64,
    title_: AbsString<Global>,
    payload_: Vec<u8>,
    tags_: Vec<AbsString<Global>>,
    blobs_: Vec<Vec<u8>>,
    kind_: Kind,
}

/// P2 的 enum 用户类型：unit / newtype / newtype(str) / tuple / struct variant。
///
/// wire 形态是 `[variant_tag, payload]` 的 2 元数组：
///
/// - `Unit`：`[variant_tag, nil]`；
/// - `Num`：`[variant_tag, u64]`；
/// - `Text`：`[variant_tag, str]`；
/// - `Pair`：`[variant_tag, [u64, str]]`；
/// - `Record`：`[variant_tag, {id: u64, name: str, flags: bin}]`。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Unit,
    Num(u64),
    Text(AbsString<Global>),
    Pair(u64, AbsString<Global>),
    Record {
        id: u64,
        name: AbsString<Global>,
        flags: Vec<u8>,
    },
    /// struct variant：payload 是 map(1)，map 内一个字段 `inner`（嵌套 struct）。
    Nested {
        inner: Inner,
    },
    /// newtype variant：payload 是另一个 enum（enum-in-enum 两层 union）。
    Deep(InnerKind),
}

/// P3 嵌套 struct 用户类型：`Kind::Nested` 的 payload。
///
/// `TAG_WIDTH = u32`（与 `Kind` 同宽）；wire 为 `map(2){code: u64, label: str}`。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Inner {
    code_: u64,
    label_: AbsString<Global>,
}

/// P3 enum-in-enum 用户类型：`Kind::Deep` 的 payload。
///
/// `TAG_WIDTH = u32`；wire 与 `Kind` 一样是 `[variant_tag, payload]` 的 2 元数组。
#[derive(Clone, Debug, PartialEq, Eq)]
enum InnerKind {
    A,
    B(u64),
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 原语（沿用 nested_probe 版本；与用户类型无关）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    U64,
    String,
    Bytes,
    /// unit variant 的 nil payload。
    Unit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKey {
    Tag(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    U64(u64),
    String(AbsString<Global>),
    Bytes(Vec<u8>),
    /// unit variant 的 nil payload。
    Null,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenEvent {
    // count：JSON 无长度头为 None；MP array/map 为 Some(len)。
    StructBegin {
        count: Option<usize>,
    },
    StructEnd,
    SeqBegin {
        count: Option<usize>,
    },
    SeqEnd,
    /// enum union 的 variant tag。
    VariantTag(u32),
    FieldKey(FieldKey),
    Value {
        kind: TokenKind,
        value: Value,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeAction {
    NeedStructBegin {
        key_width: TagWidth,
    },
    /// 保留的动作：v1 生成物不构造（设计约定；MP token 层用 `NeedFieldOrEnd` 合成 end）。
    #[allow(dead_code)]
    NeedStructEnd,
    NeedSeqBegin,
    NeedSeqEnd,
    /// 读 union 的 variant tag。
    NeedVariantTag {
        tag_width: TagWidth,
    },
    NeedFieldOrEnd,
    /// 未知长度序列的元素位置：下一 token 可能是元素，也可能是 `SeqEnd`。
    ///
    /// `kind` 是元素 leaf 的语义种类（当前子集 `Vec<T>` 的 `T` 限定为
    /// u64 / str / [u8]）。MP 侧 token 层用 Seq 帧的 `count/entries` 判定
    /// 「元素 or 结束」，parser 不再记录元素个数。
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
    Bytes(&'v [u8]),
    /// unit variant 的 nil payload。
    Null,
}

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
    /// 写 union 的 variant tag。
    WriteVariantTag {
        tag: u32,
        width: TagWidth,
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 候选组合 trait（本会话的测试本地候选，不提升到 abs_denco）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 复合层解码器候选 trait：每类型一个状态机。
///
/// 父机以 `Option<子机>` 持有嵌套类型；子机返回 [`DecodeAction::Done`] 时父机
/// 拦截、`finish()` 取回 Output 后继续收尾。`TAG_WIDTH` 是类型级配置。
trait TrMessageDecoder {
    /// 解码产物。
    type Output;

    /// 该类型字段 key 的固定宽度。
    const TAG_WIDTH: TagWidth;

    /// 首个动作（未消费任何 token 前）。
    fn start(&self) -> DecodeAction;

    /// 消费一个语义 token，返回下一步动作。
    ///
    /// # Errors
    ///
    /// schema 语义错误（未知/重复/缺失字段、类型不符、容器计数不符）返回
    /// [`TrMessageError`]。
    fn on_event(&mut self, event: TokenEvent) -> Result<DecodeAction, TrMessageError>;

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
///
/// 产品机在 ack 中回报动作完成，generator 据此推进 cursor；子机返回
/// [`EncodeAction::Done`] 时父机拦截并切换自己的收尾动作。
trait TrMessageEncoder<'v> {
    /// 该类型字段 key 的固定宽度。
    const TAG_WIDTH: TagWidth;

    /// 产生下一个编码动作（真实 cursor，不预生成计划）。
    fn next(&mut self) -> EncodeAction<'v>;

    /// 接收上一个动作的完成回报，推进 cursor。
    fn ack(&mut self, ack: EncodeAck);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// tag 计算与字段常量（类型级 const，不再需要运行时 Schema）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagWidth {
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

    const fn bytes_(self) -> usize {
        match self {
            TagWidth::U16 => 2usize,
            TagWidth::U32 => 4usize,
        }
    }
}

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

/// `Sample` 字段 key 的宽度（MP MapTag u16；`Kind` 用 u32 形成 mixed TagWidth）。
const SAMPLE_TAG_WIDTH: TagWidth = TagWidth::U16;

/// `Sample` 的字段个数（`id, title, payload, tags, blobs, kind`）。
const SAMPLE_FIELD_COUNT: usize = 6usize;

/// `Sample` 的 `kind` 字段下标（最后一个字段）。
const SAMPLE_FIELD_KIND: usize = SAMPLE_FIELD_COUNT - 1usize;

/// `Sample` 的字段名（声明顺序 = wire 顺序）。
const SAMPLE_FIELDS: [&str; SAMPLE_FIELD_COUNT] =
    ["id", "title", "payload", "tags", "blobs", "kind"];

/// `Sample` 各字段的 tag：FNV-1a 截断到 u16 值域，冲突时追加 salt 重哈希。
const SAMPLE_TAGS: [u32; SAMPLE_FIELD_COUNT] = resolve_tags_(SAMPLE_TAG_WIDTH, SAMPLE_FIELDS);

/// `Kind` 的 variant tag / 字段 key 宽度（u32，显式 mixed TagWidth）。
const KIND_TAG_WIDTH: TagWidth = TagWidth::U32;

/// `Kind` union 的固定 arity：`[variant_tag, payload]`。
const KIND_UNION_ARITY: usize = 2usize;

/// `Kind` 的 variant 个数。
const KIND_VARIANT_COUNT: usize = 7usize;

/// `Kind` 的 variant 名（声明顺序 = 编码顺序）。
const KIND_VARIANTS: [&str; KIND_VARIANT_COUNT] =
    ["Unit", "Num", "Text", "Pair", "Record", "Nested", "Deep"];

/// `Kind` 的 variant tag（u32 值域；与 struct 字段 tag 独立作用域）。
const KIND_TAGS: [u32; KIND_VARIANT_COUNT] = resolve_tags_(KIND_TAG_WIDTH, KIND_VARIANTS);

/// `Record` variant payload struct 的字段 key 宽度（与 `Kind` 同用 u32）。
const RECORD_TAG_WIDTH: TagWidth = KIND_TAG_WIDTH;

/// `Record` payload 字段个数。
const RECORD_FIELD_COUNT: usize = 3usize;

/// `Record` payload 字段名（声明顺序 = wire 顺序）。
const RECORD_FIELDS: [&str; RECORD_FIELD_COUNT] = ["id", "name", "flags"];

/// `Record` payload 字段 tag（u32 值域；独立作用域）。
const RECORD_TAGS: [u32; RECORD_FIELD_COUNT] = resolve_tags_(RECORD_TAG_WIDTH, RECORD_FIELDS);

/// `Pair` payload tuple 的固定 arity。
const PAIR_ARITY: usize = 2usize;

/// `Nested` payload struct（map(1)）的字段个数（仅 `inner`）。
const NESTED_PAYLOAD_FIELD_COUNT: usize = 1usize;

/// `Nested` payload struct 的字段名。
const NESTED_PAYLOAD_FIELDS: [&str; NESTED_PAYLOAD_FIELD_COUNT] = ["inner"];

/// `Nested` payload struct 的字段 tag（u32 值域；`Kind` 的 payload 作用域）。
const NESTED_PAYLOAD_TAGS: [u32; NESTED_PAYLOAD_FIELD_COUNT] =
    resolve_tags_(KIND_TAG_WIDTH, NESTED_PAYLOAD_FIELDS);

/// `Inner`（嵌套 struct）的字段 key 宽度：与 `Kind` 同为 u32。
const INNER_TAG_WIDTH: TagWidth = TagWidth::U32;

/// `Inner` 的字段个数。
const INNER_FIELD_COUNT: usize = 2usize;

/// `Inner` 的字段名（声明顺序 = wire 顺序）。
const INNER_FIELDS: [&str; INNER_FIELD_COUNT] = ["code", "label"];

/// `Inner` 字段 tag（u32 值域；独立作用域）。
const INNER_TAGS: [u32; INNER_FIELD_COUNT] = resolve_tags_(INNER_TAG_WIDTH, INNER_FIELDS);

/// `InnerKind`（enum-in-enum）的 variant tag 宽度：u32。
const INNER_KIND_TAG_WIDTH: TagWidth = TagWidth::U32;

/// `InnerKind` union 的固定 arity：`[variant_tag, payload]`。
const INNER_KIND_UNION_ARITY: usize = 2usize;

/// `InnerKind` 的 variant 个数。
const INNER_KIND_VARIANT_COUNT: usize = 2usize;

/// `InnerKind` 的 variant 名。
const INNER_KIND_VARIANTS: [&str; INNER_KIND_VARIANT_COUNT] = ["A", "B"];

/// `InnerKind` 的 variant tag（u32 值域；独立作用域）。
const INNER_KIND_TAGS: [u32; INNER_KIND_VARIANT_COUNT] =
    resolve_tags_(INNER_KIND_TAG_WIDTH, INNER_KIND_VARIANTS);

/// 在 const 上下文中计算 tag 数组。
///
/// 规则与 nested_probe 的 `resolve_tags_` 一致：先 `fnv1a32(name) & mask`；
/// 若与已占用的 tag 冲突，则对 `name ++ 0x1f ++ salt.to_be_bytes()` 重哈希。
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

/// 按 u32 tag 反查 `Sample` 字段下标。
fn sample_field_index_(tag: u32) -> Option<usize> {
    SAMPLE_TAGS.iter().position(|candidate| *candidate == tag)
}

/// 构造 `Sample` 第 `index` 个字段的编码侧身份。
fn sample_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index_: index,
        name_: SAMPLE_FIELDS[index],
        tag_: SAMPLE_TAGS[index],
    }
}

/// 按 u32 tag 反查 `Kind` 的 variant 下标。
fn kind_variant_index_(tag: u32) -> Option<usize> {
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
        Kind::Nested { .. } => 5usize,
        Kind::Deep(_) => 6usize,
    }
}

/// 按 u32 tag 反查 `Record` payload 字段下标。
fn record_field_index_(tag: u32) -> Option<usize> {
    RECORD_TAGS.iter().position(|candidate| *candidate == tag)
}

/// 构造 `Record` payload 第 `index` 个字段的编码侧身份。
fn record_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index_: index,
        name_: RECORD_FIELDS[index],
        tag_: RECORD_TAGS[index],
    }
}

/// 按 u32 tag 反查 `Nested` payload struct 的字段下标。
fn nested_payload_field_index_(tag: u32) -> Option<usize> {
    NESTED_PAYLOAD_TAGS
        .iter()
        .position(|candidate| *candidate == tag)
}

/// 构造 `Nested` payload struct 第 `index` 个字段的编码侧身份。
fn nested_payload_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index_: index,
        name_: NESTED_PAYLOAD_FIELDS[index],
        tag_: NESTED_PAYLOAD_TAGS[index],
    }
}

/// 按 u32 tag 反查 `Inner` 字段下标。
fn inner_field_index_(tag: u32) -> Option<usize> {
    INNER_TAGS.iter().position(|candidate| *candidate == tag)
}

/// 构造 `Inner` 第 `index` 个字段的编码侧身份。
fn inner_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index_: index,
        name_: INNER_FIELDS[index],
        tag_: INNER_TAGS[index],
    }
}

/// 按 u32 tag 反查 `InnerKind` 的 variant 下标。
fn inner_kind_variant_index_(tag: u32) -> Option<usize> {
    INNER_KIND_TAGS
        .iter()
        .position(|candidate| *candidate == tag)
}

/// 取 `InnerKind` 值对应的 variant 下标（编码侧）。
fn inner_kind_index_(inner_kind: &InnerKind) -> usize {
    match inner_kind {
        InnerKind::A => 0usize,
        InnerKind::B(_) => 1usize,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：Sample 的 parser / generator（A 风格，真实状态机）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Sample` 解码 parser 的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleDecodeState {
    Start,
    Fields,
    IdValue,
    TitleValue,
    PayloadValue,
    TagsBegin,
    TagsElem,
    BlobsBegin,
    BlobsElem,
    KindActive,
    Done,
}

/// `Sample` 的解码 parser：真实状态机 + 字段级 Vec 的「元素 or 结束」语义。
///
/// 字段级 `Vec<T>` 不再记录 `count/left`：`SeqBegin` 后统一返回
/// [`DecodeAction::NeedElemOrEnd`]，由 token 层根据容器帧决定「读元素」还是
/// 「合成 `SeqEnd`」。
struct SampleParser {
    state_: SampleDecodeState,
    seen_: [bool; SAMPLE_FIELD_COUNT],
    fields_left_: usize,
    id_: Option<u64>,
    title_: Option<AbsString<Global>>,
    payload_: Option<Vec<u8>>,
    tags_: Vec<AbsString<Global>>,
    blobs_: Vec<Vec<u8>>,
    kind_value_: Option<Kind>,
    /// enum 子机：`kind` 字段解码期间由父机持有。
    kind_parser_: Option<KindParser>,
    output_: Option<Sample>,
}

impl SampleParser {
    fn new_() -> Self {
        SampleParser {
            state_: SampleDecodeState::Start,
            seen_: [false; SAMPLE_FIELD_COUNT],
            fields_left_: 0usize,
            id_: None,
            title_: None,
            payload_: None,
            tags_: Vec::new(),
            blobs_: Vec::new(),
            kind_value_: None,
            kind_parser_: None,
            output_: None,
        }
    }

    /// 字段值完成后的公共收尾：统一回到 `NeedFieldOrEnd`。
    ///
    /// MP 无 end tag，token 层在 struct 的 `entries == count` 时用 `NeedFieldOrEnd`
    /// 合成 `StructEnd`（`NeedFieldOrEnd` 同时接受 key 与 end，符合设计 v1 约定）。
    fn after_value_(&mut self) -> DecodeAction {
        self.state_ = SampleDecodeState::Fields;
        DecodeAction::NeedFieldOrEnd
    }

    /// 记录一个已接受的字段 key（重复/超量检查）。
    fn take_field_(&mut self, index: usize) -> Result<(), TrMessageError> {
        if self.seen_[index] {
            return Err(TrMessageError::DuplicateField);
        }
        if self.fields_left_ == 0usize {
            return Err(TrMessageError::UnexpectedToken);
        }
        self.seen_[index] = true;
        self.fields_left_ -= 1usize;
        Ok(())
    }
}

impl TrMessageDecoder for SampleParser {
    type Output = Sample;

    const TAG_WIDTH: TagWidth = SAMPLE_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (SampleDecodeState::Start, TokenEvent::StructBegin { count }) => {
                let Some(count) = count else {
                    return Err(TrMessageError::CountMismatch);
                };
                if count != SAMPLE_FIELD_COUNT {
                    return Err(TrMessageError::CountMismatch);
                }
                self.fields_left_ = count;
                self.state_ = SampleDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (SampleDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Tag(tag))) => {
                let Some(index) = sample_field_index_(tag) else {
                    return Err(TrMessageError::UnknownField);
                };
                self.take_field_(index)?;
                if index == SAMPLE_FIELD_KIND {
                    // A 风格组合：创建 enum 子机并把它的首个动作交回 token 层。
                    let child = KindParser::new_();
                    let action = child.start();
                    self.kind_parser_ = Some(child);
                    self.state_ = SampleDecodeState::KindActive;
                    return Ok(action);
                }
                self.state_ = match index {
                    0usize => SampleDecodeState::IdValue,
                    1usize => SampleDecodeState::TitleValue,
                    2usize => SampleDecodeState::PayloadValue,
                    3usize => SampleDecodeState::TagsBegin,
                    _ => SampleDecodeState::BlobsBegin,
                };
                Ok(match index {
                    0usize => DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    },
                    1usize => DecodeAction::NeedValue {
                        kind: TokenKind::String,
                    },
                    2usize => DecodeAction::NeedValue {
                        kind: TokenKind::Bytes,
                    },
                    _ => DecodeAction::NeedSeqBegin,
                })
            }
            (
                SampleDecodeState::IdValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                Ok(self.after_value_())
            }
            (SampleDecodeState::IdValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (
                SampleDecodeState::TitleValue,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: Value::String(value),
                },
            ) => {
                self.title_ = Some(value);
                Ok(self.after_value_())
            }
            (SampleDecodeState::TitleValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (
                SampleDecodeState::PayloadValue,
                TokenEvent::Value {
                    kind: TokenKind::Bytes,
                    value: Value::Bytes(value),
                },
            ) => {
                self.payload_ = Some(value);
                Ok(self.after_value_())
            }
            (SampleDecodeState::PayloadValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (SampleDecodeState::TagsBegin, TokenEvent::SeqBegin { count: Some(_) }) => {
                // 未知长度语义：parser 不记录 count/left，只表达「元素 or 结束」。
                self.state_ = SampleDecodeState::TagsElem;
                Ok(DecodeAction::NeedElemOrEnd {
                    kind: TokenKind::String,
                })
            }
            (
                SampleDecodeState::TagsElem,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: Value::String(value),
                },
            ) => {
                self.tags_.push(value);
                Ok(DecodeAction::NeedElemOrEnd {
                    kind: TokenKind::String,
                })
            }
            (SampleDecodeState::TagsElem, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (SampleDecodeState::TagsElem, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            (SampleDecodeState::BlobsBegin, TokenEvent::SeqBegin { count: Some(_) }) => {
                self.state_ = SampleDecodeState::BlobsElem;
                Ok(DecodeAction::NeedElemOrEnd {
                    kind: TokenKind::Bytes,
                })
            }
            (
                SampleDecodeState::BlobsElem,
                TokenEvent::Value {
                    kind: TokenKind::Bytes,
                    value: Value::Bytes(value),
                },
            ) => {
                self.blobs_.push(value);
                Ok(DecodeAction::NeedElemOrEnd {
                    kind: TokenKind::Bytes,
                })
            }
            (SampleDecodeState::BlobsElem, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (SampleDecodeState::BlobsElem, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            // A 风格组合：把 token 事件转发给 enum 子机；子机 Done 是内部信号，
            // 父机拦截、finish() 取回 Kind，然后回到自己的字段收尾。
            (SampleDecodeState::KindActive, event) => {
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
            (SampleDecodeState::Fields, TokenEvent::StructEnd) => {
                if !self.seen_.iter().all(|seen| *seen) {
                    return Err(TrMessageError::MissingField);
                }
                if self.fields_left_ != 0usize {
                    return Err(TrMessageError::MissingField);
                }
                let id = self.id_.take().ok_or(TrMessageError::MissingField)?;
                let title = self.title_.take().ok_or(TrMessageError::MissingField)?;
                let payload = self.payload_.take().ok_or(TrMessageError::MissingField)?;
                let tags = core::mem::take(&mut self.tags_);
                let blobs = core::mem::take(&mut self.blobs_);
                let kind = self
                    .kind_value_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Sample {
                    id_: id,
                    title_: title,
                    payload_: payload,
                    tags_: tags,
                    blobs_: blobs,
                    kind_: kind,
                });
                self.state_ = SampleDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Sample, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `Sample` 编码 generator 的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleEncodeState {
    Start,
    Fields,
    TagsBegin,
    TagsElem,
    TagsEnd,
    BlobsBegin,
    BlobsElem,
    BlobsEnd,
    KindActive,
    KindEnd,
    End,
    Done,
}

/// `Sample` 的编码 generator：真实 cursor（字段下标 + 元素下标），不预生成动作。
struct SampleGen<'v> {
    value_: &'v Sample,
    state_: SampleEncodeState,
    cursor_: usize,
    elem_index_: usize,
    /// enum 子机：`kind` 字段编码期间由父机持有。
    kind_gen_: Option<KindGen<'v>>,
}

impl<'v> SampleGen<'v> {
    fn new_(value: &'v Sample) -> Self {
        SampleGen {
            value_: value,
            state_: SampleEncodeState::Start,
            cursor_: 0usize,
            elem_index_: 0usize,
            kind_gen_: None,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for SampleGen<'v> {
    const TAG_WIDTH: TagWidth = SAMPLE_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        // 先把 `&'v Sample` 复制出来，避免通过 `&mut self` 重借用丢生命周期。
        let value: &'v Sample = self.value_;
        let key_width = Self::TAG_WIDTH;
        match self.state_ {
            SampleEncodeState::Start => EncodeAction::WriteStructBegin {
                count: SAMPLE_FIELD_COUNT,
                key_width,
            },
            SampleEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: sample_field_ref_(0usize),
                    key_width,
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value.id_),
                },
                1usize => EncodeAction::WriteField {
                    field: sample_field_ref_(1usize),
                    key_width,
                    kind: TokenKind::String,
                    value: ValueRef::String(&value.title_),
                },
                2usize => EncodeAction::WriteField {
                    field: sample_field_ref_(2usize),
                    key_width,
                    kind: TokenKind::Bytes,
                    value: ValueRef::Bytes(value.payload_.as_slice()),
                },
                3usize => EncodeAction::WriteFieldBegin {
                    field: sample_field_ref_(3usize),
                    key_width,
                },
                4usize => EncodeAction::WriteFieldBegin {
                    field: sample_field_ref_(4usize),
                    key_width,
                },
                5usize => EncodeAction::WriteFieldBegin {
                    field: sample_field_ref_(5usize),
                    key_width,
                },
                _ => {
                    self.state_ = SampleEncodeState::End;
                    EncodeAction::WriteStructEnd
                }
            },
            SampleEncodeState::TagsBegin => EncodeAction::WriteSeqBegin {
                count: value.tags_.len(),
            },
            SampleEncodeState::TagsElem => {
                if self.elem_index_ < value.tags_.len() {
                    EncodeAction::WriteValue {
                        kind: TokenKind::String,
                        value: ValueRef::String(&value.tags_[self.elem_index_]),
                    }
                } else {
                    self.state_ = SampleEncodeState::TagsEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            SampleEncodeState::TagsEnd => EncodeAction::WriteFieldEnd,
            SampleEncodeState::BlobsBegin => EncodeAction::WriteSeqBegin {
                count: value.blobs_.len(),
            },
            SampleEncodeState::BlobsElem => {
                if self.elem_index_ < value.blobs_.len() {
                    EncodeAction::WriteValue {
                        kind: TokenKind::Bytes,
                        value: ValueRef::Bytes(value.blobs_[self.elem_index_].as_slice()),
                    }
                } else {
                    self.state_ = SampleEncodeState::BlobsEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            SampleEncodeState::BlobsEnd => EncodeAction::WriteFieldEnd,
            SampleEncodeState::KindActive => {
                // A 风格组合：委托 enum 子机；子机 Done 时父机发字段收尾。
                let action = match self.kind_gen_.as_mut() {
                    Some(child) => child.next(),
                    None => return EncodeAction::Done,
                };
                if action != EncodeAction::Done {
                    action
                } else {
                    self.state_ = SampleEncodeState::KindEnd;
                    EncodeAction::WriteFieldEnd
                }
            }
            SampleEncodeState::KindEnd => EncodeAction::WriteFieldEnd,
            SampleEncodeState::End => EncodeAction::WriteStructEnd,
            SampleEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (SampleEncodeState::Start, EncodeAck::StructBegin) => {
                self.cursor_ = 0usize;
                self.state_ = SampleEncodeState::Fields;
            }
            (SampleEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (SampleEncodeState::Fields, EncodeAck::FieldBegin) => match self.cursor_ {
                3usize => {
                    self.state_ = SampleEncodeState::TagsBegin;
                }
                4usize => {
                    self.state_ = SampleEncodeState::BlobsBegin;
                }
                5usize => {
                    let value: &'v Sample = self.value_;
                    self.kind_gen_ = Some(KindGen::new_(&value.kind_));
                    self.state_ = SampleEncodeState::KindActive;
                }
                _ => {}
            },
            (SampleEncodeState::TagsBegin, EncodeAck::SeqBegin) => {
                self.elem_index_ = 0usize;
                self.state_ = SampleEncodeState::TagsElem;
            }
            (SampleEncodeState::TagsElem, EncodeAck::Value) => {
                self.elem_index_ += 1usize;
            }
            (SampleEncodeState::TagsEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = 4usize;
                self.state_ = SampleEncodeState::Fields;
            }
            (SampleEncodeState::BlobsBegin, EncodeAck::SeqBegin) => {
                self.elem_index_ = 0usize;
                self.state_ = SampleEncodeState::BlobsElem;
            }
            (SampleEncodeState::BlobsElem, EncodeAck::Value) => {
                self.elem_index_ += 1usize;
            }
            (SampleEncodeState::BlobsEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = SAMPLE_FIELD_KIND;
                self.state_ = SampleEncodeState::Fields;
            }
            (SampleEncodeState::KindActive, ack) => {
                if let Some(child) = self.kind_gen_.as_mut() {
                    child.ack(ack);
                }
            }
            (SampleEncodeState::KindEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = SAMPLE_FIELD_COUNT;
                self.state_ = SampleEncodeState::Fields;
            }
            (SampleEncodeState::End, EncodeAck::StructEnd) => {
                self.state_ = SampleEncodeState::Done;
            }
            _ => {}
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：Kind enum 子机（A 风格；unit/newtype/tuple/struct variant）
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
    RecordId,
    RecordName,
    RecordFlags,
    NestedBegin,
    NestedField,
    NestedActive,
    NestedPayloadEnd,
    DeepActive,
    UnionEnd,
    Done,
}

/// `Kind` 的解码 parser：union(2) + variant payload 的真实状态机。
///
/// `Kind` 的 `TAG_WIDTH` 是 u32，variant tag 与 `Record` payload 字段 key 都按
/// u32 读取；父机 `SampleParser` 以 `Option<KindParser>` 组合它。
struct KindParser {
    state_: KindDecodeState,
    output_: Option<Kind>,
    pair_id_: Option<u64>,
    pair_text_: Option<AbsString<Global>>,
    record_seen_: [bool; RECORD_FIELD_COUNT],
    record_fields_left_: usize,
    record_id_: Option<u64>,
    record_name_: Option<AbsString<Global>>,
    record_flags_: Option<Vec<u8>>,
    /// `Nested` payload map(1) 的字段是否已出现。
    nested_seen_: bool,
    /// `Nested` 的嵌套 struct 子机（A 风格 `Option<子机>`）。
    inner_parser_: Option<InnerParser>,
    /// 子机 `finish()` 取回的 `Inner`。
    inner_value_: Option<Inner>,
    /// `Deep` 的 enum-in-enum 子机。
    inner_kind_parser_: Option<InnerKindParser>,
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
            record_id_: None,
            record_name_: None,
            record_flags_: None,
            nested_seen_: false,
            inner_parser_: None,
            inner_value_: None,
            inner_kind_parser_: None,
        }
    }

    /// `Record` 字段值完成后的公共收尾：回到等字段状态。
    ///
    /// MP 无 end tag，token 层在 `Record` struct 的 `entries == count` 时用
    /// `NeedFieldOrEnd` 合成 `StructEnd`。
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

    fn on_event(&mut self, event: TokenEvent) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (KindDecodeState::Start, TokenEvent::SeqBegin { count }) => {
                let Some(count) = count else {
                    return Err(TrMessageError::CountMismatch);
                };
                if count != KIND_UNION_ARITY {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = KindDecodeState::Tag;
                Ok(DecodeAction::NeedVariantTag {
                    tag_width: Self::TAG_WIDTH,
                })
            }
            (KindDecodeState::Tag, TokenEvent::VariantTag(tag)) => {
                let Some(index) = kind_variant_index_(tag) else {
                    return Err(TrMessageError::UnknownVariant);
                };
                let (state, action) = match index {
                    0usize => (
                        KindDecodeState::UnitValue,
                        DecodeAction::NeedValue {
                            kind: TokenKind::Unit,
                        },
                    ),
                    1usize => (
                        KindDecodeState::NumValue,
                        DecodeAction::NeedValue {
                            kind: TokenKind::U64,
                        },
                    ),
                    2usize => (
                        KindDecodeState::TextValue,
                        DecodeAction::NeedValue {
                            kind: TokenKind::String,
                        },
                    ),
                    3usize => (KindDecodeState::PairBegin, DecodeAction::NeedSeqBegin),
                    4usize => (
                        KindDecodeState::RecordBegin,
                        DecodeAction::NeedStructBegin {
                            key_width: RECORD_TAG_WIDTH,
                        },
                    ),
                    5usize => (
                        KindDecodeState::NestedBegin,
                        DecodeAction::NeedStructBegin {
                            key_width: KIND_TAG_WIDTH,
                        },
                    ),
                    _ => {
                        // Deep：payload 直接是 InnerKind union，创建子机并取首发动作。
                        let child = InnerKindParser::new_();
                        let action = child.start();
                        self.inner_kind_parser_ = Some(child);
                        (KindDecodeState::DeepActive, action)
                    }
                };
                self.state_ = state;
                Ok(action)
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
                let Some(count) = count else {
                    return Err(TrMessageError::CountMismatch);
                };
                if count != PAIR_ARITY {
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
                let Some(count) = count else {
                    return Err(TrMessageError::CountMismatch);
                };
                if count != RECORD_FIELD_COUNT {
                    return Err(TrMessageError::CountMismatch);
                }
                self.record_fields_left_ = count;
                self.state_ = KindDecodeState::RecordField;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (KindDecodeState::RecordField, TokenEvent::FieldKey(FieldKey::Tag(tag))) => {
                let Some(index) = record_field_index_(tag) else {
                    return Err(TrMessageError::UnknownField);
                };
                if self.record_seen_[index] {
                    return Err(TrMessageError::DuplicateField);
                }
                if self.record_fields_left_ == 0usize {
                    return Err(TrMessageError::UnexpectedToken);
                }
                self.record_seen_[index] = true;
                self.record_fields_left_ -= 1usize;
                self.state_ = match index {
                    0usize => KindDecodeState::RecordId,
                    1usize => KindDecodeState::RecordName,
                    _ => KindDecodeState::RecordFlags,
                };
                Ok(match index {
                    0usize => DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    },
                    1usize => DecodeAction::NeedValue {
                        kind: TokenKind::String,
                    },
                    _ => DecodeAction::NeedValue {
                        kind: TokenKind::Bytes,
                    },
                })
            }
            (
                KindDecodeState::RecordId,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.record_id_ = Some(value);
                Ok(self.after_record_value_())
            }
            (KindDecodeState::RecordId, TokenEvent::Value { .. }) => Err(TrMessageError::WrongType),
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
            (
                KindDecodeState::RecordFlags,
                TokenEvent::Value {
                    kind: TokenKind::Bytes,
                    value: Value::Bytes(value),
                },
            ) => {
                self.record_flags_ = Some(value);
                Ok(self.after_record_value_())
            }
            (KindDecodeState::RecordFlags, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (KindDecodeState::RecordField, TokenEvent::StructEnd) => {
                if !self.record_seen_.iter().all(|seen| *seen) || self.record_fields_left_ != 0usize
                {
                    return Err(TrMessageError::MissingField);
                }
                let id = self.record_id_.take().ok_or(TrMessageError::MissingField)?;
                let name = self
                    .record_name_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                let flags = self
                    .record_flags_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Kind::Record { id, name, flags });
                self.state_ = KindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (KindDecodeState::NestedBegin, TokenEvent::StructBegin { count }) => {
                // Nested 的 payload 是 map(1)：字段 `inner` 的值是嵌套 struct。
                let Some(count) = count else {
                    return Err(TrMessageError::CountMismatch);
                };
                if count != NESTED_PAYLOAD_FIELD_COUNT {
                    return Err(TrMessageError::CountMismatch);
                }
                self.nested_seen_ = false;
                self.state_ = KindDecodeState::NestedField;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (KindDecodeState::NestedField, TokenEvent::FieldKey(FieldKey::Tag(tag))) => {
                if nested_payload_field_index_(tag).is_none() {
                    return Err(TrMessageError::UnknownField);
                }
                if self.nested_seen_ {
                    return Err(TrMessageError::DuplicateField);
                }
                self.nested_seen_ = true;
                // 创建嵌套 struct 子机并取它的首个动作。
                let child = InnerParser::new_();
                let action = child.start();
                self.inner_parser_ = Some(child);
                self.state_ = KindDecodeState::NestedActive;
                Ok(action)
            }
            (KindDecodeState::NestedField, TokenEvent::StructEnd) => {
                // map(1) 结束但 `inner` 字段未出现。
                Err(TrMessageError::MissingField)
            }
            (KindDecodeState::NestedActive, event) => {
                // 子机 Done 是内部信号：父机拦截、finish() 取 Inner。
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
                // 先让 token 层用 NeedFieldOrEnd 合成 payload map(1) 的 StructEnd，
                // 再进 union 收尾（Nested 比 Deep 多一层容器）。
                self.state_ = KindDecodeState::NestedPayloadEnd;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (KindDecodeState::NestedPayloadEnd, TokenEvent::StructEnd) => {
                let inner = self
                    .inner_value_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Kind::Nested { inner });
                self.state_ = KindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (KindDecodeState::DeepActive, event) => {
                // 子机 Done 是内部信号：父机拦截、finish() 取 InnerKind。
                let child = self
                    .inner_kind_parser_
                    .as_mut()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let action = child.on_event(event)?;
                if action != DecodeAction::Done {
                    return Ok(action);
                }
                let child = self
                    .inner_kind_parser_
                    .take()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let inner_kind = child.finish().map_err(|_| TrMessageError::MissingField)?;
                self.output_ = Some(Kind::Deep(inner_kind));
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
    NestedBegin,
    NestedFieldBegin,
    NestedInner,
    NestedFieldEnd,
    NestedEnd,
    DeepActive,
    UnionEnd,
    Done,
}

/// `Kind` 的编码 generator：真实 cursor（Record 字段下标），ack 驱动推进。
struct KindGen<'v> {
    value_: &'v Kind,
    state_: KindEncodeState,
    cursor_: usize,
    /// `Nested` 的嵌套 struct 子机。
    inner_gen_: Option<InnerGen<'v>>,
    /// `Deep` 的 enum-in-enum 子机。
    inner_kind_gen_: Option<InnerKindGen<'v>>,
}

impl<'v> KindGen<'v> {
    fn new_(value: &'v Kind) -> Self {
        KindGen {
            value_: value,
            state_: KindEncodeState::Start,
            cursor_: 0usize,
            inner_gen_: None,
            inner_kind_gen_: None,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for KindGen<'v> {
    const TAG_WIDTH: TagWidth = KIND_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        // 先把 `&'v Kind` 复制出来，避免通过 `&mut self` 重借用丢生命周期。
        let value: &'v Kind = self.value_;
        let tag_width = Self::TAG_WIDTH;
        match self.state_ {
            KindEncodeState::Start => EncodeAction::WriteSeqBegin {
                count: KIND_UNION_ARITY,
            },
            KindEncodeState::Tag => EncodeAction::WriteVariantTag {
                tag: KIND_TAGS[kind_index_(value)],
                width: tag_width,
            },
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
                    Kind::Record { id, .. } => EncodeAction::WriteField {
                        field: record_field_ref_(0usize),
                        key_width: RECORD_TAG_WIDTH,
                        kind: TokenKind::U64,
                        value: ValueRef::U64(*id),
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
                2usize => match value {
                    Kind::Record { flags, .. } => EncodeAction::WriteField {
                        field: record_field_ref_(2usize),
                        key_width: RECORD_TAG_WIDTH,
                        kind: TokenKind::Bytes,
                        value: ValueRef::Bytes(flags.as_slice()),
                    },
                    _ => unreachable!("RecordField 状态只服务于 Record variant"),
                },
                _ => {
                    self.state_ = KindEncodeState::RecordEnd;
                    EncodeAction::WriteStructEnd
                }
            },
            KindEncodeState::RecordEnd => EncodeAction::WriteStructEnd,
            KindEncodeState::NestedBegin => EncodeAction::WriteStructBegin {
                count: NESTED_PAYLOAD_FIELD_COUNT,
                key_width: KIND_TAG_WIDTH,
            },
            KindEncodeState::NestedFieldBegin => EncodeAction::WriteFieldBegin {
                field: nested_payload_field_ref_(0usize),
                key_width: KIND_TAG_WIDTH,
            },
            KindEncodeState::NestedInner => {
                // A 风格组合：委托嵌套 struct 子机；子机 Done 时父机发字段收尾。
                let action = match self.inner_gen_.as_mut() {
                    Some(child) => child.next(),
                    None => return EncodeAction::Done,
                };
                if action != EncodeAction::Done {
                    action
                } else {
                    self.state_ = KindEncodeState::NestedFieldEnd;
                    EncodeAction::WriteFieldEnd
                }
            }
            KindEncodeState::NestedFieldEnd => EncodeAction::WriteFieldEnd,
            KindEncodeState::NestedEnd => EncodeAction::WriteStructEnd,
            KindEncodeState::DeepActive => {
                // A 风格组合：委托 enum-in-enum 子机；子机 Done 时父机发 union 收尾。
                let action = match self.inner_kind_gen_.as_mut() {
                    Some(child) => child.next(),
                    None => return EncodeAction::Done,
                };
                if action != EncodeAction::Done {
                    action
                } else {
                    self.state_ = KindEncodeState::UnionEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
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
                    Kind::Nested { inner } => {
                        self.inner_gen_ = Some(InnerGen::new_(inner));
                        KindEncodeState::NestedBegin
                    }
                    Kind::Deep(inner_kind) => {
                        self.inner_kind_gen_ = Some(InnerKindGen::new_(inner_kind));
                        KindEncodeState::DeepActive
                    }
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
            (KindEncodeState::NestedBegin, EncodeAck::StructBegin) => {
                self.state_ = KindEncodeState::NestedFieldBegin;
            }
            (KindEncodeState::NestedFieldBegin, EncodeAck::FieldBegin) => {
                self.state_ = KindEncodeState::NestedInner;
            }
            (KindEncodeState::NestedInner, ack) => {
                if let Some(child) = self.inner_gen_.as_mut() {
                    child.ack(ack);
                }
            }
            (KindEncodeState::NestedFieldEnd, EncodeAck::FieldEnd) => {
                self.state_ = KindEncodeState::NestedEnd;
            }
            (KindEncodeState::NestedEnd, EncodeAck::StructEnd) => {
                self.state_ = KindEncodeState::UnionEnd;
            }
            (KindEncodeState::DeepActive, ack) => {
                if let Some(child) = self.inner_kind_gen_.as_mut() {
                    child.ack(ack);
                }
            }
            (KindEncodeState::UnionEnd, EncodeAck::SeqEnd) => {
                self.state_ = KindEncodeState::Done;
            }
            _ => {}
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：Inner struct 子机 / InnerKind enum 子机（A 风格，供 Kind 组合）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Inner` 解码 parser 的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerDecodeState {
    Start,
    Fields,
    CodeValue,
    LabelValue,
    Done,
}

/// `Inner`（嵌套 struct）的解码 parser。
///
/// `TAG_WIDTH = u32`；父机 `KindParser` 以 `Option<InnerParser>` 组合它，子机
/// `Done` 由父机拦截，不直接上抛给产品机。
struct InnerParser {
    state_: InnerDecodeState,
    seen_: [bool; INNER_FIELD_COUNT],
    fields_left_: usize,
    code_: Option<u64>,
    label_: Option<AbsString<Global>>,
    output_: Option<Inner>,
}

impl InnerParser {
    fn new_() -> Self {
        InnerParser {
            state_: InnerDecodeState::Start,
            seen_: [false; INNER_FIELD_COUNT],
            fields_left_: 0usize,
            code_: None,
            label_: None,
            output_: None,
        }
    }

    /// 字段值完成后的公共收尾：统一回到 `NeedFieldOrEnd`。
    ///
    /// MP 无 end tag，token 层在 struct 的 `entries == count` 时用 `NeedFieldOrEnd`
    /// 合成 `StructEnd`。
    fn after_value_(&mut self) -> DecodeAction {
        self.state_ = InnerDecodeState::Fields;
        DecodeAction::NeedFieldOrEnd
    }
}

impl TrMessageDecoder for InnerParser {
    type Output = Inner;

    const TAG_WIDTH: TagWidth = INNER_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (InnerDecodeState::Start, TokenEvent::StructBegin { count }) => {
                let Some(count) = count else {
                    return Err(TrMessageError::CountMismatch);
                };
                if count != INNER_FIELD_COUNT {
                    return Err(TrMessageError::CountMismatch);
                }
                self.fields_left_ = count;
                self.state_ = InnerDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (InnerDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Tag(tag))) => {
                let Some(index) = inner_field_index_(tag) else {
                    return Err(TrMessageError::UnknownField);
                };
                if self.seen_[index] {
                    return Err(TrMessageError::DuplicateField);
                }
                if self.fields_left_ == 0usize {
                    return Err(TrMessageError::UnexpectedToken);
                }
                self.seen_[index] = true;
                self.fields_left_ -= 1usize;
                if index == 0usize {
                    self.state_ = InnerDecodeState::CodeValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                } else {
                    self.state_ = InnerDecodeState::LabelValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::String,
                    })
                }
            }
            (
                InnerDecodeState::CodeValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.code_ = Some(value);
                Ok(self.after_value_())
            }
            (InnerDecodeState::CodeValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (
                InnerDecodeState::LabelValue,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: Value::String(value),
                },
            ) => {
                self.label_ = Some(value);
                Ok(self.after_value_())
            }
            (InnerDecodeState::LabelValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (InnerDecodeState::Fields, TokenEvent::StructEnd) => {
                if !self.seen_.iter().all(|seen| *seen) || self.fields_left_ != 0usize {
                    return Err(TrMessageError::MissingField);
                }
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

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<Inner, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `Inner` 编码 generator 的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerEncodeState {
    Start,
    Fields,
    End,
    Done,
}

/// `Inner` 的编码 generator：真实 cursor（字段下标），ack 驱动推进。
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
    const TAG_WIDTH: TagWidth = INNER_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v Inner = self.value_;
        let key_width = Self::TAG_WIDTH;
        match self.state_ {
            InnerEncodeState::Start => EncodeAction::WriteStructBegin {
                count: INNER_FIELD_COUNT,
                key_width,
            },
            InnerEncodeState::Fields => match self.cursor_ {
                0usize => EncodeAction::WriteField {
                    field: inner_field_ref_(0usize),
                    key_width,
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value.code_),
                },
                1usize => EncodeAction::WriteField {
                    field: inner_field_ref_(1usize),
                    key_width,
                    kind: TokenKind::String,
                    value: ValueRef::String(&value.label_),
                },
                _ => {
                    self.state_ = InnerEncodeState::End;
                    EncodeAction::WriteStructEnd
                }
            },
            InnerEncodeState::End => EncodeAction::WriteStructEnd,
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
            (InnerEncodeState::End, EncodeAck::StructEnd) => {
                self.state_ = InnerEncodeState::Done;
            }
            _ => {}
        }
    }
}

/// `InnerKind` 解码 parser 的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerKindDecodeState {
    Start,
    Tag,
    AValue,
    BValue,
    UnionEnd,
    Done,
}

/// `InnerKind`（enum-in-enum）的解码 parser。
///
/// `TAG_WIDTH = u32`；父机 `KindParser` 以 `Option<InnerKindParser>` 组合它。
struct InnerKindParser {
    state_: InnerKindDecodeState,
    output_: Option<InnerKind>,
}

impl InnerKindParser {
    fn new_() -> Self {
        InnerKindParser {
            state_: InnerKindDecodeState::Start,
            output_: None,
        }
    }
}

impl TrMessageDecoder for InnerKindParser {
    type Output = InnerKind;

    const TAG_WIDTH: TagWidth = INNER_KIND_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (InnerKindDecodeState::Start, TokenEvent::SeqBegin { count }) => {
                let Some(count) = count else {
                    return Err(TrMessageError::CountMismatch);
                };
                if count != INNER_KIND_UNION_ARITY {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = InnerKindDecodeState::Tag;
                Ok(DecodeAction::NeedVariantTag {
                    tag_width: Self::TAG_WIDTH,
                })
            }
            (InnerKindDecodeState::Tag, TokenEvent::VariantTag(tag)) => {
                let Some(index) = inner_kind_variant_index_(tag) else {
                    return Err(TrMessageError::UnknownVariant);
                };
                if index == 0usize {
                    self.state_ = InnerKindDecodeState::AValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::Unit,
                    })
                } else {
                    self.state_ = InnerKindDecodeState::BValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
            }
            (
                InnerKindDecodeState::AValue,
                TokenEvent::Value {
                    kind: TokenKind::Unit,
                    value: Value::Null,
                },
            ) => {
                self.output_ = Some(InnerKind::A);
                self.state_ = InnerKindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (InnerKindDecodeState::AValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (
                InnerKindDecodeState::BValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.output_ = Some(InnerKind::B(value));
                self.state_ = InnerKindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (InnerKindDecodeState::BValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (InnerKindDecodeState::UnionEnd, TokenEvent::SeqEnd) => {
                self.state_ = InnerKindDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    #[allow(clippy::result_large_err)]
    fn finish(mut self) -> Result<InnerKind, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

/// `InnerKind` 编码 generator 的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerKindEncodeState {
    Start,
    Tag,
    AValue,
    BValue,
    UnionEnd,
    Done,
}

/// `InnerKind` 的编码 generator：真实状态机，ack 驱动推进。
struct InnerKindGen<'v> {
    value_: &'v InnerKind,
    state_: InnerKindEncodeState,
}

impl<'v> InnerKindGen<'v> {
    fn new_(value: &'v InnerKind) -> Self {
        InnerKindGen {
            value_: value,
            state_: InnerKindEncodeState::Start,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for InnerKindGen<'v> {
    const TAG_WIDTH: TagWidth = INNER_KIND_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let value: &'v InnerKind = self.value_;
        match self.state_ {
            InnerKindEncodeState::Start => EncodeAction::WriteSeqBegin {
                count: INNER_KIND_UNION_ARITY,
            },
            InnerKindEncodeState::Tag => EncodeAction::WriteVariantTag {
                tag: INNER_KIND_TAGS[inner_kind_index_(value)],
                width: Self::TAG_WIDTH,
            },
            InnerKindEncodeState::AValue => EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            },
            InnerKindEncodeState::BValue => match value {
                InnerKind::B(value) => EncodeAction::WriteValue {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(*value),
                },
                InnerKind::A => unreachable!("BValue 状态只服务于 B variant"),
            },
            InnerKindEncodeState::UnionEnd => EncodeAction::WriteSeqEnd,
            InnerKindEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        let value: &'v InnerKind = self.value_;
        match (self.state_, ack) {
            (InnerKindEncodeState::Start, EncodeAck::SeqBegin) => {
                self.state_ = InnerKindEncodeState::Tag;
            }
            (InnerKindEncodeState::Tag, EncodeAck::VariantTag) => {
                self.state_ = match value {
                    InnerKind::A => InnerKindEncodeState::AValue,
                    InnerKind::B(_) => InnerKindEncodeState::BValue,
                };
            }
            (InnerKindEncodeState::AValue, EncodeAck::Value) => {
                self.state_ = InnerKindEncodeState::UnionEnd;
            }
            (InnerKindEncodeState::BValue, EncodeAck::Value) => {
                self.state_ = InnerKindEncodeState::UnionEnd;
            }
            (InnerKindEncodeState::UnionEnd, EncodeAck::SeqEnd) => {
                self.state_ = InnerKindEncodeState::Done;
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
    Mp(MpDecodeKind),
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
            "pg 产品机错误（{:?}），本次读取 {}，累计 {} 字节",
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EncodeProbeError {
    kind_: MpEncodeKind,
    written_: usize,
    sum_: usize,
}

impl EncodeProbeError {
    fn new_(kind: MpEncodeKind, written: usize, sum: usize) -> Self {
        EncodeProbeError {
            kind_: kind,
            written_: written,
            sum_: sum,
        }
    }
}

impl fmt::Display for EncodeProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "pg 编码产品机错误（{:?}），本次写入 {}，累计 {} 字节",
            self.kind_, self.written_, self.sum_
        )
    }
}

impl core::error::Error for EncodeProbeError {}

impl TrEncodeError for EncodeProbeError {
    fn written(&self) -> usize {
        self.written_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码 token 层
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderStatus {
    Progress { read: usize, needed: usize },
    Done { read: usize, count: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerKind {
    Array,
    Map,
}

struct ContainerHeaderDec {
    kind_: ContainerKind,
    stage_: u8,
    pos_: usize,
    buf_: [u8; 4usize],
}

impl ContainerHeaderDec {
    fn new_(kind: ContainerKind) -> Self {
        ContainerHeaderDec {
            kind_: kind,
            stage_: 0u8,
            pos_: 0usize,
            buf_: [0u8; 4usize],
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<HeaderStatus, ProbeError> {
        let mut read = 0usize;
        loop {
            if self.stage_ == 0u8 {
                let Some(&tag) = rx.get(read) else {
                    return Ok(HeaderStatus::Progress {
                        read,
                        needed: 1usize,
                    });
                };
                read += 1usize;
                match (self.kind_, tag) {
                    (ContainerKind::Array, 0x90u8..=0x9fu8) => {
                        return Ok(HeaderStatus::Done {
                            read,
                            count: (tag & 0x0fu8) as usize,
                        });
                    }
                    (ContainerKind::Map, 0x80u8..=0x8fu8) => {
                        return Ok(HeaderStatus::Done {
                            read,
                            count: (tag & 0x0fu8) as usize,
                        });
                    }
                    (ContainerKind::Array, 0xdcu8) | (ContainerKind::Map, 0xdeu8) => {
                        self.stage_ = 2u8;
                    }
                    (ContainerKind::Array, 0xddu8) | (ContainerKind::Map, 0xdfu8) => {
                        self.stage_ = 4u8;
                    }
                    _ => {
                        return Err(ProbeError::new_(
                            ErrorKind::Mp(MpDecodeKind::InvalidTag),
                            read - 1usize,
                            0usize,
                        ));
                    }
                }
            } else {
                let width = self.stage_ as usize;
                while read < rx.len() && self.pos_ < width {
                    self.buf_[self.pos_] = rx[read];
                    self.pos_ += 1usize;
                    read += 1usize;
                }
                if self.pos_ < width {
                    return Ok(HeaderStatus::Progress {
                        read,
                        needed: width - self.pos_,
                    });
                }
                let count = if width == 2usize {
                    u16::from_be_bytes([self.buf_[0], self.buf_[1]]) as usize
                } else {
                    u32::from_be_bytes(self.buf_) as usize
                };
                return Ok(HeaderStatus::Done { read, count });
            }
        }
    }
}

struct TagDec {
    width_: TagWidth,
    marker_done_: bool,
    pos_: usize,
    buf_: [u8; 4usize],
}

impl TagDec {
    fn new_(width: TagWidth) -> Self {
        TagDec {
            width_: width,
            marker_done_: false,
            pos_: 0usize,
            buf_: [0u8; 4usize],
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TagStatus, ProbeError> {
        let mut read = 0usize;
        let expected = match self.width_ {
            TagWidth::U16 => 0xcdu8,
            TagWidth::U32 => 0xceu8,
        };
        if !self.marker_done_ {
            let Some(&marker) = rx.first() else {
                return Ok(TagStatus::Progress {
                    read: 0,
                    needed: 1usize,
                });
            };
            if marker != expected {
                return Err(ProbeError::new_(
                    ErrorKind::Mp(MpDecodeKind::InvalidTag),
                    0usize,
                    0usize,
                ));
            }
            self.marker_done_ = true;
            read = 1usize;
        }
        let width = self.width_.bytes_();
        while read < rx.len() && self.pos_ < width {
            self.buf_[self.pos_] = rx[read];
            self.pos_ += 1usize;
            read += 1usize;
        }
        if self.pos_ < width {
            return Ok(TagStatus::Progress {
                read,
                needed: width - self.pos_,
            });
        }
        let tag = if width == 2usize {
            u16::from_be_bytes([self.buf_[0], self.buf_[1]]) as u32
        } else {
            u32::from_be_bytes(self.buf_)
        };
        Ok(TagStatus::Done { read, tag })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagStatus {
    Progress { read: usize, needed: usize },
    Done { read: usize, tag: u32 },
}

enum LeafDecoder {
    U64(U64Decoder),
    Str(StrDecoder),
    Bytes(BytesDecoder),
}

enum LeafOutput {
    U64(u64),
    Str(AbsString<Global>),
    Bytes(Vec<u8>),
}

impl LeafDecoder {
    fn new_for_(kind: TokenKind) -> Self {
        match kind {
            TokenKind::U64 => LeafDecoder::U64(U64Decoder::new()),
            TokenKind::String => LeafDecoder::Str(StrDecoder::new()),
            TokenKind::Bytes => LeafDecoder::Bytes(BytesDecoder::new()),
            TokenKind::Unit => unreachable!("Unit 直接读 nil"),
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        match self {
            LeafDecoder::U64(decoder) => decoder.machine().feed(rx),
            LeafDecoder::Str(decoder) => decoder.machine().feed(rx),
            LeafDecoder::Bytes(decoder) => decoder.machine().feed(rx),
        }
    }

    #[allow(clippy::result_large_err)]
    fn take_output_(self) -> Result<LeafOutput, Self> {
        match self {
            LeafDecoder::U64(decoder) => decoder
                .try_into_output()
                .map(LeafOutput::U64)
                .map_err(LeafDecoder::U64),
            LeafDecoder::Str(decoder) => decoder
                .try_into_output()
                .map(LeafOutput::Str)
                .map_err(LeafDecoder::Str),
            LeafDecoder::Bytes(decoder) => decoder
                .try_into_output()
                .map(LeafOutput::Bytes)
                .map_err(LeafDecoder::Bytes),
        }
    }
}

enum ContainerFrame {
    Seq {
        count: usize,
        entries: usize,
    },
    Struct {
        count: usize,
        entries: usize,
        key_width: TagWidth,
    },
}

struct DecodeState {
    stack_: Vec<ContainerFrame>,
    /// 未读完的多字节容器头（count > 15 时跨 feed 保留）。
    active_header_: Option<ContainerHeaderDec>,
    active_tag_: Option<TagDec>,
    tag_is_field_: bool,
    active_value_: Option<LeafDecoder>,
    total_: usize,
}

/// 泛型化后的解码产品机：token 状态 + parser 引用 + 累计偏移。
///
/// 产品机是唯一知道窗口与 `total` 的层；`P` 只看到语义 token 与动作。
struct MpMessageDecoder<'a, P: TrMessageDecoder> {
    parser_: &'a mut P,
    state_: &'a mut DecodeState,
    action_: DecodeAction,
}

impl<P: TrMessageDecoder> MpMessageDecoder<'_, P> {
    fn progress_(&mut self, read: usize, needed: usize) -> DecodeMachineStatus {
        self.state_.total_ += read;
        DecodeMachineStatus::Progress { read, needed }
    }

    fn parent_is_seq_(&self) -> bool {
        matches!(self.state_.stack_.last(), Some(ContainerFrame::Seq { .. }))
    }

    fn consume_element_(&mut self) {
        if let Some(ContainerFrame::Seq { entries, .. }) = self.state_.stack_.last_mut() {
            *entries += 1usize;
        }
    }

    fn consume_key_(&mut self) {
        if let Some(ContainerFrame::Struct { entries, .. }) = self.state_.stack_.last_mut() {
            *entries += 1usize;
        }
    }

    fn next_action_(&mut self, event: TokenEvent, read: usize) -> Result<(), ProbeError> {
        self.action_ = self.parser_.on_event(event).map_err(|err| {
            ProbeError::new_(ErrorKind::Message(err), read, self.state_.total_ + read)
        })?;
        Ok(())
    }
}

impl<P: TrMessageDecoder> TrDecodeMachine for MpMessageDecoder<'_, P> {
    type Error = ProbeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        loop {
            if self.state_.active_value_.is_some() {
                let status = {
                    let decoder = self.state_.active_value_.as_mut().expect("value 存在");
                    decoder.feed_(&rx[read..])
                };
                match status {
                    Ok(DecodeMachineStatus::Progress {
                        read: value_read,
                        needed,
                    }) => {
                        read += value_read;
                        return Ok(self.progress_(read, needed));
                    }
                    Ok(DecodeMachineStatus::Success {
                        read: value_read, ..
                    }) => {
                        read += value_read;
                        let decoder = self.state_.active_value_.take().expect("value 存在");
                        let output = match decoder.take_output_() {
                            Ok(output) => output,
                            Err(decoder) => {
                                self.state_.active_value_ = Some(decoder);
                                return Err(ProbeError::new_(
                                    ErrorKind::Mp(MpDecodeKind::InvalidTag),
                                    read,
                                    self.state_.total_ + read,
                                ));
                            }
                        };
                        let (kind, value) = match output {
                            LeafOutput::U64(value) => (TokenKind::U64, Value::U64(value)),
                            LeafOutput::Str(value) => (TokenKind::String, Value::String(value)),
                            LeafOutput::Bytes(value) => (TokenKind::Bytes, Value::Bytes(value)),
                        };
                        self.consume_element_();
                        self.next_action_(TokenEvent::Value { kind, value }, read)?;
                    }
                    Err(err) => {
                        let value_read = err.read();
                        return Err(ProbeError::new_(
                            ErrorKind::Mp(err.kind()),
                            read + value_read,
                            self.state_.total_ + read + value_read,
                        ));
                    }
                }
                continue;
            }
            if self.state_.active_tag_.is_some() {
                let status = {
                    let decoder = self.state_.active_tag_.as_mut().expect("tag 存在");
                    decoder.feed_(&rx[read..])
                };
                match status {
                    Ok(TagStatus::Progress {
                        read: tag_read,
                        needed,
                    }) => {
                        read += tag_read;
                        return Ok(self.progress_(read, needed));
                    }
                    Ok(TagStatus::Done {
                        read: tag_read,
                        tag,
                    }) => {
                        read += tag_read;
                        self.state_.active_tag_ = None;
                        let is_field = self.state_.tag_is_field_;
                        if is_field {
                            self.consume_key_();
                        } else {
                            self.consume_element_();
                        }
                        let event = if is_field {
                            TokenEvent::FieldKey(FieldKey::Tag(tag))
                        } else {
                            TokenEvent::VariantTag(tag)
                        };
                        self.next_action_(event, read)?;
                    }
                    Err(err) => {
                        return Err(ProbeError::new_(
                            err.kind_,
                            read + err.read_,
                            self.state_.total_ + read + err.read_,
                        ));
                    }
                }
                continue;
            }
            match self.action_ {
                DecodeAction::NeedStructBegin { key_width } => {
                    // 多字节头（count > 15）会跨 feed；部分状态必须存在 token 层里，
                    // 否则下一次 feed 会丢失已读的 header marker。
                    let mut decoder = self
                        .state_
                        .active_header_
                        .take()
                        .unwrap_or_else(|| ContainerHeaderDec::new_(ContainerKind::Map));
                    match decoder.feed_(&rx[read..]) {
                        Ok(HeaderStatus::Progress {
                            read: header_read,
                            needed,
                        }) => {
                            self.state_.active_header_ = Some(decoder);
                            read += header_read;
                            return Ok(self.progress_(read, needed));
                        }
                        Ok(HeaderStatus::Done {
                            read: header_read,
                            count,
                        }) => {
                            read += header_read;
                            if self.parent_is_seq_() {
                                self.consume_element_();
                            }
                            self.state_.stack_.push(ContainerFrame::Struct {
                                count,
                                entries: 0usize,
                                key_width,
                            });
                            self.next_action_(
                                TokenEvent::StructBegin { count: Some(count) },
                                read,
                            )?;
                        }
                        Err(err) => {
                            return Err(ProbeError::new_(
                                err.kind_,
                                read + err.read_,
                                self.state_.total_ + read + err.read_,
                            ));
                        }
                    }
                }
                DecodeAction::NeedSeqBegin => {
                    let mut decoder = self
                        .state_
                        .active_header_
                        .take()
                        .unwrap_or_else(|| ContainerHeaderDec::new_(ContainerKind::Array));
                    match decoder.feed_(&rx[read..]) {
                        Ok(HeaderStatus::Progress {
                            read: header_read,
                            needed,
                        }) => {
                            self.state_.active_header_ = Some(decoder);
                            read += header_read;
                            return Ok(self.progress_(read, needed));
                        }
                        Ok(HeaderStatus::Done {
                            read: header_read,
                            count,
                        }) => {
                            read += header_read;
                            if self.parent_is_seq_() {
                                self.consume_element_();
                            }
                            self.state_.stack_.push(ContainerFrame::Seq {
                                count,
                                entries: 0usize,
                            });
                            self.next_action_(TokenEvent::SeqBegin { count: Some(count) }, read)?;
                        }
                        Err(err) => {
                            return Err(ProbeError::new_(
                                err.kind_,
                                read + err.read_,
                                self.state_.total_ + read + err.read_,
                            ));
                        }
                    }
                }
                DecodeAction::NeedVariantTag { tag_width } => {
                    if self.state_.active_tag_.is_none() {
                        self.state_.tag_is_field_ = false;
                        self.state_.active_tag_ = Some(TagDec::new_(tag_width));
                    }
                }
                DecodeAction::NeedFieldOrEnd => {
                    if self.state_.active_tag_.is_none() {
                        // MP 无 end tag：当前 struct 的 count 已用尽时合成 StructEnd，
                        // 这样 parser 不需要构造 `NeedStructEnd`。
                        let exhausted = matches!(
                            self.state_.stack_.last(),
                            Some(ContainerFrame::Struct { count, entries, .. }) if entries >= count
                        );
                        if exhausted {
                            let frame = self.state_.stack_.pop().ok_or_else(|| {
                                ProbeError::new_(
                                    ErrorKind::Message(TrMessageError::UnexpectedToken),
                                    read,
                                    self.state_.total_ + read,
                                )
                            })?;
                            let ContainerFrame::Struct { .. } = frame else {
                                return Err(ProbeError::new_(
                                    ErrorKind::Message(TrMessageError::UnexpectedToken),
                                    read,
                                    self.state_.total_ + read,
                                ));
                            };
                            self.next_action_(TokenEvent::StructEnd, read)?;
                            continue;
                        }
                        let key_width = match self.state_.stack_.last() {
                            Some(ContainerFrame::Struct { key_width, .. }) => *key_width,
                            _ => {
                                return Err(ProbeError::new_(
                                    ErrorKind::Message(TrMessageError::UnexpectedToken),
                                    read,
                                    self.state_.total_ + read,
                                ));
                            }
                        };
                        self.state_.tag_is_field_ = true;
                        self.state_.active_tag_ = Some(TagDec::new_(key_width));
                    }
                }
                DecodeAction::NeedElemOrEnd { kind } => {
                    // MP 有 count 头：Seq 帧 entries < count 时按 kind 读元素；
                    // 用尽时合成 SeqEnd（parser 不记录元素个数）。
                    let (count, entries) = match self.state_.stack_.last() {
                        Some(ContainerFrame::Seq { count, entries }) => (*count, *entries),
                        _ => {
                            return Err(ProbeError::new_(
                                ErrorKind::Message(TrMessageError::UnexpectedToken),
                                read,
                                self.state_.total_ + read,
                            ));
                        }
                    };
                    if entries >= count {
                        let frame = self.state_.stack_.pop().ok_or_else(|| {
                            ProbeError::new_(
                                ErrorKind::Message(TrMessageError::UnexpectedToken),
                                read,
                                self.state_.total_ + read,
                            )
                        })?;
                        let ContainerFrame::Seq { count, entries } = frame else {
                            return Err(ProbeError::new_(
                                ErrorKind::Message(TrMessageError::UnexpectedToken),
                                read,
                                self.state_.total_ + read,
                            ));
                        };
                        if count != entries {
                            return Err(ProbeError::new_(
                                ErrorKind::Message(TrMessageError::CountMismatch),
                                read,
                                self.state_.total_ + read,
                            ));
                        }
                        self.next_action_(TokenEvent::SeqEnd, read)?;
                    } else if kind == TokenKind::Unit {
                        // `Vec<Unit>` 不在当前子集；防御路径与 NeedValue{Unit} 相同。
                        let Some(&tag) = rx.get(read) else {
                            return Ok(self.progress_(read, 1usize));
                        };
                        if tag != 0xc0u8 {
                            return Err(ProbeError::new_(
                                ErrorKind::Mp(MpDecodeKind::InvalidTag),
                                read,
                                self.state_.total_ + read,
                            ));
                        }
                        read += 1usize;
                        self.consume_element_();
                        self.next_action_(
                            TokenEvent::Value {
                                kind: TokenKind::Unit,
                                value: Value::Null,
                            },
                            read,
                        )?;
                    } else {
                        self.state_.active_value_ = Some(LeafDecoder::new_for_(kind));
                    }
                }
                DecodeAction::NeedValue { kind } => {
                    if kind == TokenKind::Unit {
                        let Some(&tag) = rx.get(read) else {
                            return Ok(self.progress_(read, 1usize));
                        };
                        if tag != 0xc0u8 {
                            return Err(ProbeError::new_(
                                ErrorKind::Mp(MpDecodeKind::InvalidTag),
                                read,
                                self.state_.total_ + read,
                            ));
                        }
                        read += 1usize;
                        self.consume_element_();
                        self.next_action_(
                            TokenEvent::Value {
                                kind: TokenKind::Unit,
                                value: Value::Null,
                            },
                            read,
                        )?;
                    } else {
                        self.state_.active_value_ = Some(LeafDecoder::new_for_(kind));
                    }
                }
                DecodeAction::NeedStructEnd => {
                    let frame = self.state_.stack_.pop().ok_or_else(|| {
                        ProbeError::new_(
                            ErrorKind::Message(TrMessageError::UnexpectedToken),
                            read,
                            self.state_.total_ + read,
                        )
                    })?;
                    let ContainerFrame::Struct { count, entries, .. } = frame else {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(TrMessageError::UnexpectedToken),
                            read,
                            self.state_.total_ + read,
                        ));
                    };
                    if count != entries {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(TrMessageError::CountMismatch),
                            read,
                            self.state_.total_ + read,
                        ));
                    }
                    self.next_action_(TokenEvent::StructEnd, read)?;
                }
                DecodeAction::NeedSeqEnd => {
                    let frame = self.state_.stack_.pop().ok_or_else(|| {
                        ProbeError::new_(
                            ErrorKind::Message(TrMessageError::UnexpectedToken),
                            read,
                            self.state_.total_ + read,
                        )
                    })?;
                    let ContainerFrame::Seq { count, entries } = frame else {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(TrMessageError::UnexpectedToken),
                            read,
                            self.state_.total_ + read,
                        ));
                    };
                    if count != entries {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(TrMessageError::CountMismatch),
                            read,
                            self.state_.total_ + read,
                        ));
                    }
                    self.next_action_(TokenEvent::SeqEnd, read)?;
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

/// `Sample` 的解码器：持有 `SampleParser`，把 token 层与 parser 组装成产品机。
struct SampleDecoder {
    parser_: SampleParser,
    state_: DecodeState,
}

impl SampleDecoder {
    fn new_() -> Self {
        SampleDecoder {
            parser_: SampleParser::new_(),
            state_: DecodeState {
                stack_: Vec::new(),
                active_header_: None,
                active_tag_: None,
                tag_is_field_: false,
                active_value_: None,
                total_: 0usize,
            },
        }
    }
}

impl TrDecoder<Sample> for SampleDecoder {
    type Error = ProbeError;
    type Machine<'a> = MpMessageDecoder<'a, SampleParser>;
    type Output = Sample;

    fn machine(&mut self) -> Self::Machine<'_> {
        let action = self.parser_.start();
        MpMessageDecoder {
            parser_: &mut self.parser_,
            state_: &mut self.state_,
            action_: action,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        let SampleDecoder { parser_, state_ } = self;
        match parser_.finish() {
            Ok(sample) => Ok(sample),
            Err(parser_) => Err(SampleDecoder { parser_, state_ }),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码 token 层
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeTokenStatus {
    Progress { written: usize, needed: usize },
    Done { written: usize },
}

struct WriterError {
    kind_: MpEncodeKind,
    written_: usize,
}

fn array_header_(count: usize) -> ([u8; 5usize], usize) {
    if count <= 0x0fusize {
        ([0x90u8 | count as u8, 0u8, 0u8, 0u8, 0u8], 1usize)
    } else if count <= u16::MAX as usize {
        let bytes = (count as u16).to_be_bytes();
        ([0xdcu8, bytes[0], bytes[1], 0u8, 0u8], 3usize)
    } else {
        let bytes = (count as u32).to_be_bytes();
        ([0xddu8, bytes[0], bytes[1], bytes[2], bytes[3]], 5usize)
    }
}

fn map_header_(count: usize) -> ([u8; 5usize], usize) {
    if count <= 0x0fusize {
        ([0x80u8 | count as u8, 0u8, 0u8, 0u8, 0u8], 1usize)
    } else if count <= u16::MAX as usize {
        let bytes = (count as u16).to_be_bytes();
        ([0xdeu8, bytes[0], bytes[1], 0u8, 0u8], 3usize)
    } else {
        let bytes = (count as u32).to_be_bytes();
        ([0xdfu8, bytes[0], bytes[1], bytes[2], bytes[3]], 5usize)
    }
}

fn tag_bytes_(tag: u32, width: TagWidth) -> ([u8; 5usize], usize) {
    match width {
        TagWidth::U16 => {
            let bytes = (tag as u16).to_be_bytes();
            ([0xcdu8, bytes[0], bytes[1], 0u8, 0u8], 3usize)
        }
        TagWidth::U32 => {
            let bytes = tag.to_be_bytes();
            ([0xceu8, bytes[0], bytes[1], bytes[2], bytes[3]], 5usize)
        }
    }
}

struct BytesWriter {
    bytes_: [u8; 5usize],
    len_: usize,
    pos_: usize,
}

impl BytesWriter {
    fn new_(bytes: [u8; 5usize], len: usize) -> Self {
        BytesWriter {
            bytes_: bytes,
            len_: len,
            pos_: 0usize,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> EncodeTokenStatus {
        if self.pos_ == self.len_ {
            return EncodeTokenStatus::Done { written: 0usize };
        }
        if tx.is_empty() {
            return EncodeTokenStatus::Progress {
                written: 0usize,
                needed: self.len_ - self.pos_,
            };
        }
        let take = (self.len_ - self.pos_).min(tx.len());
        tx[..take].copy_from_slice(&self.bytes_[self.pos_..self.pos_ + take]);
        self.pos_ += take;
        if self.pos_ == self.len_ {
            EncodeTokenStatus::Done { written: take }
        } else {
            EncodeTokenStatus::Progress {
                written: take,
                needed: self.len_ - self.pos_,
            }
        }
    }
}

enum LeafEncoder<'v> {
    U64(U64Encoder),
    Str(StrEncoder<'v>),
    Bytes(BytesEncoder<'v>),
    Nil { pos_: usize },
}

impl<'v> LeafEncoder<'v> {
    fn new_(kind: TokenKind, value: ValueRef<'v>) -> Self {
        match (kind, value) {
            (TokenKind::U64, ValueRef::U64(value)) => LeafEncoder::U64(U64Encoder::new(value)),
            (TokenKind::String, ValueRef::String(value)) => {
                LeafEncoder::Str(StrEncoder::new(value))
            }
            (TokenKind::Bytes, ValueRef::Bytes(value)) => {
                LeafEncoder::Bytes(BytesEncoder::new(value))
            }
            (TokenKind::Unit, _) => LeafEncoder::Nil { pos_: 0usize },
            _ => panic!("kind 与 value 不一致"),
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        match self {
            LeafEncoder::U64(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Str(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Bytes(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Nil { pos_ } => {
                if *pos_ == 0usize {
                    if tx.is_empty() {
                        return Ok(EncodeMachineStatus::Progress {
                            written: 0usize,
                            needed: 1usize,
                        });
                    }
                    tx[0] = 0xc0u8;
                    *pos_ = 1usize;
                    return Ok(EncodeMachineStatus::Success {
                        written: 1usize,
                        sum: 1usize,
                    });
                }
                Ok(EncodeMachineStatus::Success {
                    written: 0usize,
                    sum: 1usize,
                })
            }
        }
    }
}

enum ActionWriter<'v> {
    Bytes(BytesWriter),
    Leaf(LeafEncoder<'v>),
    Field {
        field_: FieldRef,
        key_width_: TagWidth,
        kind_: TokenKind,
        value_: ValueRef<'v>,
        tag_: Option<BytesWriter>,
        leaf_: Option<LeafEncoder<'v>>,
    },
    Noop,
}

impl<'v> ActionWriter<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, WriterError> {
        match self {
            ActionWriter::Bytes(writer) => Ok(writer.feed_(tx)),
            ActionWriter::Leaf(encoder) => match encoder.feed_(tx) {
                Ok(EncodeMachineStatus::Progress { written, needed }) => {
                    Ok(EncodeTokenStatus::Progress { written, needed })
                }
                Ok(EncodeMachineStatus::Success { written, .. }) => {
                    Ok(EncodeTokenStatus::Done { written })
                }
                Err(err) => Err(WriterError {
                    kind_: err.kind(),
                    written_: err.written(),
                }),
            },
            ActionWriter::Field {
                field_,
                key_width_,
                kind_,
                value_,
                tag_,
                leaf_,
            } => {
                let mut written = 0usize;
                if tag_.is_none() {
                    let (bytes, len) = tag_bytes_(field_.tag_, *key_width_);
                    *tag_ = Some(BytesWriter::new_(bytes, len));
                }
                match tag_.as_mut().expect("tag 存在").feed_(&mut tx[written..]) {
                    EncodeTokenStatus::Progress {
                        written: tag_written,
                        needed,
                    } => {
                        written += tag_written;
                        return Ok(EncodeTokenStatus::Progress { written, needed });
                    }
                    EncodeTokenStatus::Done {
                        written: tag_written,
                    } => {
                        written += tag_written;
                    }
                }
                if leaf_.is_none() {
                    *leaf_ = Some(LeafEncoder::new_(*kind_, *value_));
                }
                match leaf_.as_mut().expect("leaf 存在").feed_(&mut tx[written..]) {
                    Ok(EncodeMachineStatus::Progress {
                        written: leaf_written,
                        needed,
                    }) => {
                        written += leaf_written;
                        Ok(EncodeTokenStatus::Progress { written, needed })
                    }
                    Ok(EncodeMachineStatus::Success {
                        written: leaf_written,
                        ..
                    }) => {
                        written += leaf_written;
                        Ok(EncodeTokenStatus::Done { written })
                    }
                    Err(err) => Err(WriterError {
                        kind_: err.kind(),
                        written_: written + err.written(),
                    }),
                }
            }
            ActionWriter::Noop => Ok(EncodeTokenStatus::Done { written: 0usize }),
        }
    }
}

struct EncodeState<'v> {
    active_: Option<(ActionWriter<'v>, EncodeAck)>,
    total_: usize,
}

/// 泛型化后的编码产品机：token 状态 + generator 引用 + ack 驱动。
struct MpMessageEncoder<'a, 'v, G: TrMessageEncoder<'v>> {
    generator_: &'a mut G,
    state_: &'a mut EncodeState<'v>,
}

fn make_writer_<'v>(action: EncodeAction<'v>) -> (ActionWriter<'v>, EncodeAck) {
    match action {
        EncodeAction::WriteStructBegin { count, .. } => {
            let (bytes, len) = map_header_(count);
            (
                ActionWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::StructBegin,
            )
        }
        EncodeAction::WriteStructEnd => (ActionWriter::Noop, EncodeAck::StructEnd),
        EncodeAction::WriteSeqBegin { count } => {
            let (bytes, len) = array_header_(count);
            (
                ActionWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::SeqBegin,
            )
        }
        EncodeAction::WriteSeqEnd => (ActionWriter::Noop, EncodeAck::SeqEnd),
        EncodeAction::WriteVariantTag { tag, width } => {
            let (bytes, len) = tag_bytes_(tag, width);
            (
                ActionWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::VariantTag,
            )
        }
        EncodeAction::WriteFieldBegin { field, key_width } => {
            let (bytes, len) = tag_bytes_(field.tag_, key_width);
            (
                ActionWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::FieldBegin,
            )
        }
        EncodeAction::WriteFieldEnd => (ActionWriter::Noop, EncodeAck::FieldEnd),
        EncodeAction::WriteField {
            field,
            key_width,
            kind,
            value,
        } => (
            ActionWriter::Field {
                field_: field,
                key_width_: key_width,
                kind_: kind,
                value_: value,
                tag_: None,
                leaf_: None,
            },
            EncodeAck::Field,
        ),
        EncodeAction::WriteValue { kind, value } => (
            ActionWriter::Leaf(LeafEncoder::new_(kind, value)),
            EncodeAck::Value,
        ),
        EncodeAction::Done => unreachable!("Done 不创建 writer"),
    }
}

impl<'v, G: TrMessageEncoder<'v>> TrEncodeMachine for MpMessageEncoder<'_, 'v, G> {
    type Error = EncodeProbeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let mut written = 0usize;
        loop {
            if self.state_.active_.is_some() {
                let status = {
                    let (writer, _) = self.state_.active_.as_mut().expect("active 存在");
                    writer.feed_(&mut tx[written..])
                };
                match status {
                    Ok(EncodeTokenStatus::Progress {
                        written: token_written,
                        needed,
                    }) => {
                        written += token_written;
                        self.state_.total_ += written;
                        return Ok(EncodeMachineStatus::Progress { written, needed });
                    }
                    Ok(EncodeTokenStatus::Done {
                        written: token_written,
                    }) => {
                        written += token_written;
                        let (_, ack) = self.state_.active_.take().expect("active 存在");
                        self.generator_.ack(ack);
                    }
                    Err(err) => {
                        return Err(EncodeProbeError::new_(
                            err.kind_,
                            written + err.written_,
                            self.state_.total_ + written + err.written_,
                        ));
                    }
                }
                continue;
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
                    let (writer, ack) = make_writer_(action);
                    self.state_.active_ = Some((writer, ack));
                }
            }
        }
    }
}

/// `Sample` 的编码器：持有 `SampleGen`，把 token 层与 generator 组装成产品机。
struct SampleEncoder<'v> {
    generator_: SampleGen<'v>,
    state_: EncodeState<'v>,
}

impl<'v> SampleEncoder<'v> {
    fn new_(value: &'v Sample) -> Self {
        SampleEncoder {
            generator_: SampleGen::new_(value),
            state_: EncodeState {
                active_: None,
                total_: 0usize,
            },
        }
    }
}

impl<'v> TrEncoder<Sample> for SampleEncoder<'v> {
    type Error = EncodeProbeError;
    type Machine<'a>
        = MpMessageEncoder<'a, 'v, SampleGen<'v>>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpMessageEncoder {
            generator_: &mut self.generator_,
            state_: &mut self.state_,
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动（与 nested_probe 相同：窗口消费、total 累加、错误 rebase）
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
                    // 沿用 nested_probe 的异步编码写入方式：输出缓冲是
                    // `MaybeUninit<u8>`，状态机按「写入后立即提交有效前缀」的契约
                    // 填充，因此这里把未初始化区视作可写字节切片。该 unsafe 块
                    // 来自基线 driver，不是 P1 新增。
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

/// 同步编码（1 字节切片 `Write` 汇聚到 `Vec`）。
fn encode_sync_bytes_(sample: &Sample) -> Result<Vec<u8>, String> {
    let mut encoder = SampleEncoder::new_(sample);
    let mut out = Vec::new();
    encode_sync_impl_(&mut encoder, &mut out).map_err(|err| format!("同步编码失败：{err}"))?;
    Ok(out)
}

/// 真实异步编码（1 字节 demand 的 `SliceBuffWrite`）。
fn encode_async_bytes_(sample: &Sample) -> Result<Vec<u8>, String> {
    let mut encoder = SampleEncoder::new_(sample);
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

/// 同步解码（容量 1 的 `BufReader`，即 1 字节窗口）。
fn decode_sync_bytes_(bytes: &[u8]) -> Result<Sample, DriveError<ProbeError, std::io::Error>> {
    let mut reader = std::io::BufReader::with_capacity(1usize, bytes);
    decode_sync_impl_(SampleDecoder::new_(), &mut reader)
}

/// 真实异步解码（1 字节 demand 的 `SliceBuffRead`）。
fn decode_async_bytes_(bytes: &[u8]) -> Result<Sample, String> {
    let mut reader = SliceBuffRead::new(bytes);
    match block_on_(decode_async_impl_(
        SampleDecoder::new_(),
        &mut reader,
        NonCancellableToken::new(),
    )) {
        Ok(sample) => Ok(sample),
        Err(DriveError::Machine(err)) => Err(format!("异步解码失败：{err}")),
        Err(other) => Err(format!("异步解码出现设备/契约错误：{other:?}")),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 校验场景（P2 验证）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 构造 MP tag 字节序列（u16：`0xcd`+2B；u32：`0xce`+4B）。
fn tag_bytes_vec_(tag: u32, width: TagWidth) -> Vec<u8> {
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

/// 追加 `Sample` 第 `index` 个字段的 key 字节。
fn push_sample_field_key_(bytes: &mut Vec<u8>, index: usize) {
    bytes.extend(tag_bytes_vec_(SAMPLE_TAGS[index], SAMPLE_TAG_WIDTH));
}

/// 追加 `Record` payload 第 `index` 个字段的 key 字节。
fn push_record_field_key_(bytes: &mut Vec<u8>, index: usize) {
    bytes.extend(tag_bytes_vec_(RECORD_TAGS[index], RECORD_TAG_WIDTH));
}

/// 追加 `Kind` 的 union 头（`0x92`）与 variant tag 字节。
fn push_kind_union_prefix_(bytes: &mut Vec<u8>, variant: usize) {
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_vec_(KIND_TAGS[variant], KIND_TAG_WIDTH));
}

/// 返回 `Kind` 的 variant 名（打印用）。
fn kind_label_(kind: &Kind) -> &'static str {
    match kind {
        Kind::Unit => "Unit",
        Kind::Num(_) => "Num",
        Kind::Text(_) => "Text",
        Kind::Pair(..) => "Pair",
        Kind::Record { .. } => "Record",
        Kind::Nested { .. } => "Nested",
        Kind::Deep(_) => "Deep",
    }
}

/// 构造到达 `Sample.kind` 字段（含其字段 key）的字节前缀。
///
/// id=1、title=""、payload=""、tags=[]、blobs=[]，共 25 字节；随后即 enum
/// union 的字节，用于构造 enum 错误用例。
fn enum_prefix_bytes_() -> Vec<u8> {
    let mut bytes = vec![0x86u8];
    push_sample_field_key_(&mut bytes, 0usize);
    bytes.push(0x01u8); // id = 1（fixint）
    push_sample_field_key_(&mut bytes, 1usize);
    bytes.push(0xa0u8); // 空 str
    push_sample_field_key_(&mut bytes, 2usize);
    bytes.extend_from_slice(&[0xc4u8, 0x00u8]); // 空 bin
    push_sample_field_key_(&mut bytes, 3usize);
    bytes.push(0x90u8); // 空 tags seq
    push_sample_field_key_(&mut bytes, 4usize);
    bytes.push(0x90u8); // 空 blobs seq
    push_sample_field_key_(&mut bytes, 5usize);
    bytes
}

/// 构造到达 `Nested` 的 payload map(1) 内 `Inner` 前的字节前缀。
///
/// 返回 prefix(25) + union 头 + Nested vtag + map(1) 头 + `inner` 字段 key，
/// 共 37 字节；随后应为 `Inner` 的 map(2) 头。
fn nested_inner_prefix_bytes_() -> Vec<u8> {
    let mut bytes = enum_prefix_bytes_();
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_vec_(KIND_TAGS[5], KIND_TAG_WIDTH));
    bytes.push(0x81u8); // Nested payload map(1)
    bytes.extend(tag_bytes_vec_(NESTED_PAYLOAD_TAGS[0], KIND_TAG_WIDTH));
    bytes
}

/// 构造到达 `Deep` 的 payload（`InnerKind` union 头）前的字节前缀。
///
/// 返回 prefix(25) + union 头 + Deep vtag，共 31 字节；随后应为 `InnerKind`
/// union 的数组头。
fn deep_inner_prefix_bytes_() -> Vec<u8> {
    let mut bytes = enum_prefix_bytes_();
    bytes.push(0x92u8);
    bytes.extend(tag_bytes_vec_(KIND_TAGS[6], KIND_TAG_WIDTH));
    bytes
}

/// 构造「id/title/payload 可变、tags/blobs 为空、kind 为给定 tail」的期望 wire。
fn build_expected_wire_(
    id_value: u8,
    title_encoded: &[u8],
    payload_encoded: &[u8],
    kind_tail: &[u8],
) -> Vec<u8> {
    let mut bytes = vec![0x86u8];
    push_sample_field_key_(&mut bytes, 0usize);
    bytes.push(id_value);
    push_sample_field_key_(&mut bytes, 1usize);
    bytes.extend_from_slice(title_encoded);
    push_sample_field_key_(&mut bytes, 2usize);
    bytes.extend_from_slice(payload_encoded);
    push_sample_field_key_(&mut bytes, 3usize);
    bytes.push(0x90u8);
    push_sample_field_key_(&mut bytes, 4usize);
    bytes.push(0x90u8);
    push_sample_field_key_(&mut bytes, 5usize);
    bytes.extend_from_slice(kind_tail);
    bytes
}

/// 比较两段字节，失败时给出首个差异位置和实际/期望字节。
fn compare_bytes_(label: &str, actual: &[u8], expected: &[u8]) -> Result<(), String> {
    if actual == expected {
        return Ok(());
    }
    let pos = actual
        .iter()
        .zip(expected.iter())
        .position(|(actual_byte, expected_byte)| actual_byte != expected_byte)
        .unwrap_or(actual.len().min(expected.len()));
    Err(format!(
        "{label}：第 {pos} 字节起不同，实际 {actual:02x?}，期望 {expected:02x?}"
    ))
}

/// 校验单个样本的编码/解码往返。
///
/// Verify one sample: sync and async encoders must agree, and both decoders
/// must reproduce the input through one-byte windows.
///
/// - 手段：先用同步与真实异步两套编码各编一次；再用 1 字节窗口的同步
///   `BufReader` 与 1 字节 demand 的异步 driver 解同步编码结果。
/// - 判断：两套编码字节完全相同；两个解码结果都等于输入。
/// - 返回：同步编码的字节长度。
fn verify_sample_(sample: &Sample) -> Result<usize, String> {
    let sync_bytes = encode_sync_bytes_(sample)?;
    let async_bytes = encode_async_bytes_(sample)?;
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

/// 校验 wire 形状（逐字节断言六个样本）。
///
/// Verify the wire shape byte-for-byte for six samples.
///
/// - 手段：构造 Unit / Record / Pair / Nested / Deep(A) / Deep(B) 六个样本的
///   期望字节序列（含 MP 头、各层字段 key、值编码、enum union、嵌套 struct 与
///   enum-in-enum payload 布局）。
/// - 判断：同步编码结果与期望序列逐字节相等；覆盖以下形状：
///   `Sample` map 头 `0x86`、enum union 头 `0x92`、Unit payload `0xc0`、
///   Pair 内层 tuple 头 `0x92`、Record payload map 头 `0x83`、Nested payload
///   map(1) 头 `0x81` 与 `Inner` map(2) 头 `0x82`、Deep 的两层 `0x92`、
///   InnerKind unit nil `0xc0`，以及各层 u32 tag 的 `0xce`+4B。
fn check_wire_shape_() -> Result<(), String> {
    // 1) Unit：[variant_tag, nil]，payload 为 0xc0。
    let unit = Sample {
        id_: 7u64,
        title_: AbsString::from("hi"),
        payload_: vec![1u8, 2u8],
        tags_: Vec::new(),
        blobs_: Vec::new(),
        kind_: Kind::Unit,
    };
    let mut unit_kind = Vec::new();
    push_kind_union_prefix_(&mut unit_kind, 0usize);
    unit_kind.push(0xc0u8);
    let expected = build_expected_wire_(
        0x07u8,
        &[0xa2u8, b'h', b'i'],
        &[0xc4, 0x02, 1, 2],
        &unit_kind,
    );
    compare_bytes_("Unit 样本 wire", &encode_sync_bytes_(&unit)?, &expected)?;

    // 2) Record：payload 是 map(3)，字段 key 为 u32 tag，flags 是 bin leaf。
    let record = Sample {
        id_: 1u64,
        title_: AbsString::from("r"),
        payload_: Vec::new(),
        tags_: Vec::new(),
        blobs_: Vec::new(),
        kind_: Kind::Record {
            id: 99u64,
            name: AbsString::from("z"),
            flags: vec![0xaau8],
        },
    };
    let mut record_kind = Vec::new();
    push_kind_union_prefix_(&mut record_kind, 4usize);
    record_kind.push(0x83u8); // Record payload map(3)
    push_record_field_key_(&mut record_kind, 0usize);
    record_kind.push(0x63u8); // id = 99（fixint）
    push_record_field_key_(&mut record_kind, 1usize);
    record_kind.extend_from_slice(&[0xa1u8, b'z']);
    push_record_field_key_(&mut record_kind, 2usize);
    record_kind.extend_from_slice(&[0xc4u8, 0x01u8, 0xaau8]);
    let expected = build_expected_wire_(0x01u8, &[0xa1u8, b'r'], &[0xc4, 0x00], &record_kind);
    compare_bytes_("Record 样本 wire", &encode_sync_bytes_(&record)?, &expected)?;

    // 3) Pair：payload 是内层 tuple seq(2)，头为 0x92。
    let pair = Sample {
        id_: 2u64,
        title_: AbsString::from("p"),
        payload_: Vec::new(),
        tags_: Vec::new(),
        blobs_: Vec::new(),
        kind_: Kind::Pair(5u64, AbsString::from("q")),
    };
    let mut pair_kind = Vec::new();
    push_kind_union_prefix_(&mut pair_kind, 3usize);
    pair_kind.push(0x92u8); // Pair payload tuple(2)
    pair_kind.push(0x05u8);
    pair_kind.extend_from_slice(&[0xa1u8, b'q']);
    let expected = build_expected_wire_(0x02u8, &[0xa1u8, b'p'], &[0xc4, 0x00], &pair_kind);
    compare_bytes_("Pair 样本 wire", &encode_sync_bytes_(&pair)?, &expected)?;

    // 4) Nested：payload map(1){inner: Inner map(2){code, label}}，各层 u32 tag。
    let nested = Sample {
        id_: 1u64,
        title_: AbsString::from("r"),
        payload_: Vec::new(),
        tags_: Vec::new(),
        blobs_: Vec::new(),
        kind_: Kind::Nested {
            inner: Inner {
                code_: 99u64,
                label_: AbsString::from("z"),
            },
        },
    };
    let mut nested_kind = Vec::new();
    push_kind_union_prefix_(&mut nested_kind, 5usize);
    nested_kind.push(0x81u8); // Nested payload map(1)
    nested_kind.extend(tag_bytes_vec_(NESTED_PAYLOAD_TAGS[0], KIND_TAG_WIDTH));
    nested_kind.push(0x82u8); // Inner map(2)
    nested_kind.extend(tag_bytes_vec_(INNER_TAGS[0], INNER_TAG_WIDTH));
    nested_kind.push(0x63u8); // code = 99（fixint）
    nested_kind.extend(tag_bytes_vec_(INNER_TAGS[1], INNER_TAG_WIDTH));
    nested_kind.extend_from_slice(&[0xa1u8, b'z']);
    let expected = build_expected_wire_(0x01u8, &[0xa1u8, b'r'], &[0xc4, 0x00], &nested_kind);
    compare_bytes_("Nested 样本 wire", &encode_sync_bytes_(&nested)?, &expected)?;

    // 5) Deep(A)：外层 union + InnerKind union 两层 0x92，unit payload 为 0xc0。
    let deep_a = Sample {
        id_: 2u64,
        title_: AbsString::from("d"),
        payload_: Vec::new(),
        tags_: Vec::new(),
        blobs_: Vec::new(),
        kind_: Kind::Deep(InnerKind::A),
    };
    let mut deep_a_kind = Vec::new();
    push_kind_union_prefix_(&mut deep_a_kind, 6usize);
    deep_a_kind.push(0x92u8); // InnerKind union
    deep_a_kind.extend(tag_bytes_vec_(INNER_KIND_TAGS[0], INNER_KIND_TAG_WIDTH));
    deep_a_kind.push(0xc0u8); // unit nil
    let expected = build_expected_wire_(0x02u8, &[0xa1u8, b'd'], &[0xc4, 0x00], &deep_a_kind);
    compare_bytes_(
        "Deep(A) 样本 wire",
        &encode_sync_bytes_(&deep_a)?,
        &expected,
    )?;

    // 6) Deep(B(7))：同两层 union，InnerKind newtype payload 为 u64。
    let deep_b = Sample {
        id_: 3u64,
        title_: AbsString::from("e"),
        payload_: Vec::new(),
        tags_: Vec::new(),
        blobs_: Vec::new(),
        kind_: Kind::Deep(InnerKind::B(7u64)),
    };
    let mut deep_b_kind = Vec::new();
    push_kind_union_prefix_(&mut deep_b_kind, 6usize);
    deep_b_kind.push(0x92u8); // InnerKind union
    deep_b_kind.extend(tag_bytes_vec_(INNER_KIND_TAGS[1], INNER_KIND_TAG_WIDTH));
    deep_b_kind.push(0x07u8);
    let expected = build_expected_wire_(0x03u8, &[0xa1u8, b'e'], &[0xc4, 0x00], &deep_b_kind);
    compare_bytes_(
        "Deep(B) 样本 wire",
        &encode_sync_bytes_(&deep_b)?,
        &expected,
    )?;

    Ok(())
}

/// 校验一个字节级错误用例：`TrMessageError` 类别与绝对偏移。
///
/// Verify a byte-level error case: message error category and absolute offset.
///
/// - 手段：用 1 字节窗口同步解码给定字节，读取 `ProbeError`。
/// - 判断：`kind_` 等于期望的 `ErrorKind::Message(..)`，`sum_` 等于期望的
///   绝对偏移（累计已消费字节数）。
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

/// 校验一个字节级 MP token 层错误用例：`MpDecodeKind` 类别与绝对偏移。
///
/// Verify a byte-level token-layer error: MP error kind and absolute offset.
fn check_mp_error_(
    bytes: &[u8],
    expected: MpDecodeKind,
    expected_sum: usize,
) -> Result<(), String> {
    match decode_sync_bytes_(bytes) {
        Err(DriveError::Machine(err)) => {
            let expected_kind = ErrorKind::Mp(expected);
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
fn check_truncated_(bytes: &[u8]) -> Result<(), String> {
    match decode_sync_bytes_(bytes) {
        Err(DriveError::Contract) => Ok(()),
        Ok(sample) => Err(format!("期望截断失败，实际成功：{sample:?}")),
        Err(other) => Err(format!("期望契约错误，实际：{other:?}")),
    }
}

/// 校验 `Sample` 缺字段分支（parser 事件级）。
///
/// Verify the `Sample` `MissingField` branch at the parser event level.
///
/// - 手段：直接向 `SampleParser` 投递 `StructBegin{6}`、前四个字段的
///   key/value（tags 为空 seq），然后投递 `StructEnd`，跳过 blobs 与 kind。
/// - 判断：`on_event(StructEnd)` 返回 `TrMessageError::MissingField`。
///
/// 说明：MP 的 struct 结束由 header count 决定（无 end tag），字节层的缺字段
/// 会先被 token 层合成/截断逻辑拦截，因此该防御分支无法从字节层直接触发。
fn check_parser_missing_field_() -> Result<(), String> {
    let mut parser = SampleParser::new_();
    let events = [
        TokenEvent::StructBegin {
            count: Some(SAMPLE_FIELD_COUNT),
        },
        TokenEvent::FieldKey(FieldKey::Tag(SAMPLE_TAGS[0])),
        TokenEvent::Value {
            kind: TokenKind::U64,
            value: Value::U64(1u64),
        },
        TokenEvent::FieldKey(FieldKey::Tag(SAMPLE_TAGS[1])),
        TokenEvent::Value {
            kind: TokenKind::String,
            value: Value::String(AbsString::from("t")),
        },
        TokenEvent::FieldKey(FieldKey::Tag(SAMPLE_TAGS[2])),
        TokenEvent::Value {
            kind: TokenKind::Bytes,
            value: Value::Bytes(Vec::new()),
        },
        TokenEvent::FieldKey(FieldKey::Tag(SAMPLE_TAGS[3])),
        TokenEvent::SeqBegin {
            count: Some(0usize),
        },
        TokenEvent::SeqEnd,
    ];
    for event in events {
        parser
            .on_event(event)
            .map_err(|err| format!("准备事件流时失败：{err:?}"))?;
    }
    match parser.on_event(TokenEvent::StructEnd) {
        Err(TrMessageError::MissingField) => Ok(()),
        Err(other) => Err(format!("期望 MissingField，实际 {other:?}")),
        Ok(action) => Err(format!("期望 MissingField，实际成功：{action:?}")),
    }
}

/// 校验 `Record` 缺字段分支（parser 事件级）。
///
/// Verify the `Record` `MissingField` branch at the parser event level.
///
/// - 手段：直接向 `KindParser` 投递 union(2) + `Record` variant tag +
///   `StructBegin{3}` + id/name 两个字段，然后投递 `StructEnd`（缺 flags）。
/// - 判断：`on_event(StructEnd)` 返回 `TrMessageError::MissingField`。
fn check_parser_record_missing_field_() -> Result<(), String> {
    let mut parser = KindParser::new_();
    let events = [
        TokenEvent::SeqBegin {
            count: Some(KIND_UNION_ARITY),
        },
        TokenEvent::VariantTag(KIND_TAGS[4]),
        TokenEvent::StructBegin {
            count: Some(RECORD_FIELD_COUNT),
        },
        TokenEvent::FieldKey(FieldKey::Tag(RECORD_TAGS[0])),
        TokenEvent::Value {
            kind: TokenKind::U64,
            value: Value::U64(1u64),
        },
        TokenEvent::FieldKey(FieldKey::Tag(RECORD_TAGS[1])),
        TokenEvent::Value {
            kind: TokenKind::String,
            value: Value::String(AbsString::from("n")),
        },
    ];
    for event in events {
        parser
            .on_event(event)
            .map_err(|err| format!("准备事件流时失败：{err:?}"))?;
    }
    match parser.on_event(TokenEvent::StructEnd) {
        Err(TrMessageError::MissingField) => Ok(()),
        Err(other) => Err(format!("期望 MissingField，实际 {other:?}")),
        Ok(action) => Err(format!("期望 MissingField，实际成功：{action:?}")),
    }
}

/// 校验 `Record` 字段 payload 类型不符（parser 事件级）。
///
/// Verify the `Record` field payload `WrongType` branch at the parser event
/// level.
///
/// - 手段：直接向 `KindParser` 投递 union(2) + `Record` tag + `StructBegin{3}`
///   + id 字段 key，然后投递 kind=String 的 `Value`（id 应为 u64）。
/// - 判断：`on_event(Value)` 返回 `TrMessageError::WrongType`。
///
/// 说明：字节层 token 的解码 kind 由 parser 动作决定（`NeedValue{U64}` 只会
/// 解出 u64 或 token 层 `InvalidTag`），因此 `WrongType` 是 parser 防御分支，
/// 只能事件级触发；字节层类型不符由下面的 `InvalidTag` 用例覆盖。
fn check_parser_record_wrong_type_() -> Result<(), String> {
    let mut parser = KindParser::new_();
    let events = [
        TokenEvent::SeqBegin {
            count: Some(KIND_UNION_ARITY),
        },
        TokenEvent::VariantTag(KIND_TAGS[4]),
        TokenEvent::StructBegin {
            count: Some(RECORD_FIELD_COUNT),
        },
        TokenEvent::FieldKey(FieldKey::Tag(RECORD_TAGS[0])),
    ];
    for event in events {
        parser
            .on_event(event)
            .map_err(|err| format!("准备事件流时失败：{err:?}"))?;
    }
    match parser.on_event(TokenEvent::Value {
        kind: TokenKind::String,
        value: Value::String(AbsString::from("x")),
    }) {
        Err(TrMessageError::WrongType) => Ok(()),
        Err(other) => Err(format!("期望 WrongType，实际 {other:?}")),
        Ok(action) => Err(format!("期望 WrongType，实际成功：{action:?}")),
    }
}

/// 校验 `Nested` 缺 `Inner.code`（parser 事件级）。
///
/// Verify `Nested` losing `Inner.code` at the parser event level.
///
/// - 手段：向 `KindParser` 投递 union(2) + `Nested` tag + payload map(1) +
///   `inner` 字段 + `Inner` map(2) + 仅 label 字段，然后投递 `StructEnd`。
/// - 判断：子机 `InnerParser` 在 `StructEnd` 时返回 `TrMessageError::MissingField`，
///   经父机 `KindParser` 原样上报。
fn check_parser_nested_missing_field_() -> Result<(), String> {
    let mut parser = KindParser::new_();
    let events = [
        TokenEvent::SeqBegin {
            count: Some(KIND_UNION_ARITY),
        },
        TokenEvent::VariantTag(KIND_TAGS[5]),
        TokenEvent::StructBegin {
            count: Some(NESTED_PAYLOAD_FIELD_COUNT),
        },
        TokenEvent::FieldKey(FieldKey::Tag(NESTED_PAYLOAD_TAGS[0])),
        TokenEvent::StructBegin {
            count: Some(INNER_FIELD_COUNT),
        },
        // 只给 label，缺 code。
        TokenEvent::FieldKey(FieldKey::Tag(INNER_TAGS[1])),
        TokenEvent::Value {
            kind: TokenKind::String,
            value: Value::String(AbsString::from("x")),
        },
    ];
    for event in events {
        parser
            .on_event(event)
            .map_err(|err| format!("准备事件流时失败：{err:?}"))?;
    }
    match parser.on_event(TokenEvent::StructEnd) {
        Err(TrMessageError::MissingField) => Ok(()),
        Err(other) => Err(format!("期望 MissingField，实际 {other:?}")),
        Ok(action) => Err(format!("期望 MissingField，实际成功：{action:?}")),
    }
}

/// 校验 `Deep` 的 `InnerKind` 事件级 `WrongType`。
///
/// Verify `InnerKind` `WrongType` under `Deep` at the parser event level.
///
/// - 手段：向 `KindParser` 投递外层 union(2) + `Deep` tag（创建子机）+
///   `InnerKind` union(2) + `A` tag（应为 unit payload），然后投递 u64 `Value`。
/// - 判断：子机 `InnerKindParser` 返回 `TrMessageError::WrongType`，经父机上报。
///
/// 说明：字节层 token 的解码 kind 由 parser 动作决定（`NeedValue{Unit}` 只会
/// 解出 nil 或 token 层 `InvalidTag`），因此 `WrongType` 只能事件级触发。
fn check_parser_deep_wrong_type_() -> Result<(), String> {
    let mut parser = KindParser::new_();
    let events = [
        TokenEvent::SeqBegin {
            count: Some(KIND_UNION_ARITY),
        },
        TokenEvent::VariantTag(KIND_TAGS[6]),
        TokenEvent::SeqBegin {
            count: Some(INNER_KIND_UNION_ARITY),
        },
        TokenEvent::VariantTag(INNER_KIND_TAGS[0]),
    ];
    for event in events {
        parser
            .on_event(event)
            .map_err(|err| format!("准备事件流时失败：{err:?}"))?;
    }
    match parser.on_event(TokenEvent::Value {
        kind: TokenKind::U64,
        value: Value::U64(1u64),
    }) {
        Err(TrMessageError::WrongType) => Ok(()),
        Err(other) => Err(format!("期望 WrongType，实际 {other:?}")),
        Ok(action) => Err(format!("期望 WrongType，实际成功：{action:?}")),
    }
}

/// 把解码动作格式化为可打印名字（动作序列对比用）。
fn action_label_(action: &DecodeAction) -> String {
    match action {
        DecodeAction::NeedStructBegin { .. } => String::from("NeedStructBegin"),
        DecodeAction::NeedStructEnd => String::from("NeedStructEnd"),
        DecodeAction::NeedSeqBegin => String::from("NeedSeqBegin"),
        DecodeAction::NeedSeqEnd => String::from("NeedSeqEnd"),
        DecodeAction::NeedVariantTag { .. } => String::from("NeedVariantTag"),
        DecodeAction::NeedFieldOrEnd => String::from("NeedFieldOrEnd"),
        DecodeAction::NeedElemOrEnd { kind } => format!("NeedElemOrEnd({kind:?})"),
        DecodeAction::NeedValue { kind } => format!("NeedValue({kind:?})"),
        DecodeAction::Done => String::from("Done"),
    }
}

/// 校验 MP `Vec` 解码动作序列（事件级）。
///
/// Verify the MP `Vec` decode action sequence at the parser event level.
///
/// - 手段 / Method：向 `SampleParser` 投递 `StructBegin{6}`、`tags` 字段 key、
///   `SeqBegin{count:2}`、两个 `Value`、`SeqEnd`，收集每次返回的动作。
///   / Feed the parser a struct begin, the tags key, seq begin, two values and
///   seq end, collecting the returned actions.
/// - 判断 / Criteria：序列为 `NeedFieldOrEnd`（StructBegin 后）、`NeedSeqBegin`、
///   `NeedElemOrEnd`×3、`NeedFieldOrEnd`（最后一个 `NeedElemOrEnd` 由 token 层在
///   `entries == count` 时消费为 `SeqEnd`）；失败时返回错误说明。
///   / The sequence is `NeedFieldOrEnd` (after StructBegin), `NeedSeqBegin`,
///   `NeedElemOrEnd` x3, `NeedFieldOrEnd`; the last `NeedElemOrEnd` is consumed
///   by the token layer as `SeqEnd` when `entries == count`.
fn check_elem_or_end_action_sequence_() -> Result<Vec<DecodeAction>, String> {
    let mut parser = SampleParser::new_();
    let events = [
        TokenEvent::StructBegin {
            count: Some(SAMPLE_FIELD_COUNT),
        },
        TokenEvent::FieldKey(FieldKey::Tag(SAMPLE_TAGS[3])),
        TokenEvent::SeqBegin {
            count: Some(2usize),
        },
        TokenEvent::Value {
            kind: TokenKind::String,
            value: Value::String(AbsString::from("a")),
        },
        TokenEvent::Value {
            kind: TokenKind::String,
            value: Value::String(AbsString::from("b")),
        },
        TokenEvent::SeqEnd,
    ];
    let mut actions = Vec::new();
    for event in events {
        let action = parser
            .on_event(event)
            .map_err(|err| format!("准备事件流时失败：{err:?}"))?;
        actions.push(action);
    }
    let expected = [
        // StructBegin 后回 `NeedFieldOrEnd`（等 id/... 字段）。
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedSeqBegin,
        DecodeAction::NeedElemOrEnd {
            kind: TokenKind::String,
        },
        DecodeAction::NeedElemOrEnd {
            kind: TokenKind::String,
        },
        DecodeAction::NeedElemOrEnd {
            kind: TokenKind::String,
        },
        DecodeAction::NeedFieldOrEnd,
    ];
    if actions.as_slice() != expected.as_slice() {
        return Err(format!("动作序列不符：实际 {actions:?}"));
    }
    Ok(actions)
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
// main：P3 验证
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn main() {
    let mut failed = 0usize;

    println!("Sample 字段 tag（u16）：{SAMPLE_TAGS:?}");
    println!("Kind variant tag（u32）：{KIND_TAGS:?}");
    println!("Nested payload 字段 tag（u32）：{NESTED_PAYLOAD_TAGS:?}");
    println!("Record 字段 tag（u32）：{RECORD_TAGS:?}");
    println!("Inner 字段 tag（u32）：{INNER_TAGS:?}");
    println!("InnerKind variant tag（u32）：{INNER_KIND_TAGS:?}");

    // 1. 11 个样本：P2 的 5 种 variant + Nested（label 空/非空）+
    //    Deep(A)/Deep(B) + 16 元素多字节头回归 + Record(flags 空)。
    let samples = [
        // 0 Unit
        Sample {
            id_: 1u64,
            title_: AbsString::from("hello"),
            payload_: vec![0x01u8, 0x02u8, 0x03u8],
            tags_: vec![AbsString::from("a"), AbsString::from("bb")],
            blobs_: vec![vec![1u8, 2u8], Vec::new()],
            kind_: Kind::Unit,
        },
        // 1 Num（tags 空）
        Sample {
            id_: 2u64,
            title_: AbsString::from("tags-empty"),
            payload_: Vec::new(),
            tags_: Vec::new(),
            blobs_: vec![vec![9u8]],
            kind_: Kind::Num(42u64),
        },
        // 2 Text（blobs 空）
        Sample {
            id_: 3u64,
            title_: AbsString::from("blobs-empty"),
            payload_: Vec::new(),
            tags_: vec![AbsString::from("x")],
            blobs_: Vec::new(),
            kind_: Kind::Text(AbsString::from("enum-text")),
        },
        // 3 Pair（blobs 含空 bin）
        Sample {
            id_: 4u64,
            title_: AbsString::from("empty-bin"),
            payload_: Vec::new(),
            tags_: Vec::new(),
            blobs_: vec![Vec::new(), vec![0u8], Vec::new()],
            kind_: Kind::Pair(7u64, AbsString::from("pair")),
        },
        // 4 Record（flags 非空；多元素）
        Sample {
            id_: 5u64,
            title_: AbsString::from("many"),
            payload_: vec![0xffu8, 0xfeu8, 0xfdu8],
            tags_: vec![
                AbsString::from("one"),
                AbsString::from("two"),
                AbsString::from("three"),
            ],
            blobs_: vec![vec![1u8], vec![2u8, 3u8], vec![4u8, 5u8, 6u8]],
            kind_: Kind::Record {
                id: 77u64,
                name: AbsString::from("rec"),
                flags: vec![0xaau8, 0xbbu8],
            },
        },
        // 5 Nested（inner label 非空）
        Sample {
            id_: 6u64,
            title_: AbsString::from("nested"),
            payload_: Vec::new(),
            tags_: vec![AbsString::from("n")],
            blobs_: vec![Vec::new()],
            kind_: Kind::Nested {
                inner: Inner {
                    code_: 11u64,
                    label_: AbsString::from("inner-label"),
                },
            },
        },
        // 6 Nested（inner label 空）
        Sample {
            id_: 7u64,
            title_: AbsString::from("nested-empty-label"),
            payload_: Vec::new(),
            tags_: Vec::new(),
            blobs_: Vec::new(),
            kind_: Kind::Nested {
                inner: Inner {
                    code_: 0u64,
                    label_: AbsString::from(""),
                },
            },
        },
        // 7 Deep(A)
        Sample {
            id_: 8u64,
            title_: AbsString::from("deep-a"),
            payload_: Vec::new(),
            tags_: Vec::new(),
            blobs_: Vec::new(),
            kind_: Kind::Deep(InnerKind::A),
        },
        // 8 Deep(B)
        Sample {
            id_: 9u64,
            title_: AbsString::from("deep-b"),
            payload_: Vec::new(),
            tags_: Vec::new(),
            blobs_: Vec::new(),
            kind_: Kind::Deep(InnerKind::B(123u64)),
        },
        // 9 回归：16 个元素触发 array16 多字节容器头（0xdc + 2B count），
        //   覆盖「多字节头跨 1 字节窗口」的 token 层状态保留。
        Sample {
            id_: 10u64,
            title_: AbsString::from("many-16"),
            payload_: Vec::new(),
            tags_: (0u32..16u32)
                .map(|index| AbsString::from(format!("t{index}").as_str()))
                .collect(),
            blobs_: vec![Vec::new(); 16usize],
            kind_: Kind::Unit,
        },
        // 10 Record（flags 空）
        Sample {
            id_: 11u64,
            title_: AbsString::from("record-empty-flags"),
            payload_: Vec::new(),
            tags_: Vec::new(),
            blobs_: Vec::new(),
            kind_: Kind::Record {
                id: 0u64,
                name: AbsString::from(""),
                flags: Vec::new(),
            },
        },
    ];
    for (index, sample) in samples.iter().enumerate() {
        let label = format!("样本 {index}（{}）", kind_label_(&sample.kind_));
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

    // 2. wire 形状：Sample 0x86、union 0x92、Nested map(1) 0x81 / Inner map(2)
    //    0x82、Deep 两层 0x92、InnerKind nil 0xc0、各层 u32 tag 0xce+4B。
    report_check_(
        &mut failed,
        "wire 形状（Unit/Record/Pair/Nested/Deep(A)/Deep(B) 逐字节断言）",
        check_wire_shape_(),
    );

    // 2.1 额外输出：MP `Vec` 解码动作序列（改动前 NeedValue×N + NeedSeqEnd，
    //     改动后 NeedElemOrEnd×N；事件序列与 wire 字节不变）。
    match check_elem_or_end_action_sequence_() {
        Ok(actions) => {
            let labels: Vec<String> = actions.iter().map(action_label_).collect();
            println!(
                "[ok] MP Vec 解码动作序列（tags 2 元素）：{}",
                labels.join(" -> ")
            );
        }
        Err(message) => {
            failed += 1usize;
            println!("[FAIL] MP Vec 解码动作序列：{message}");
        }
    }

    // 3. 错误用例（1 字节窗口；类别 + 绝对偏移）。
    // ---- P1/P2 保留 ----
    // 3.1 Sample 未知字段 tag。
    let unknown_sample_tag = (0u32..=0xffffu32)
        .find(|tag| !SAMPLE_TAGS.contains(tag))
        .expect("u16 值域内一定存在未知 Sample 字段 tag");
    let mut unknown_field_bytes = vec![0x86u8];
    unknown_field_bytes.extend(tag_bytes_vec_(unknown_sample_tag, SAMPLE_TAG_WIDTH));
    report_check_(
        &mut failed,
        "错误用例 1（Sample 未知字段 tag）：UnknownField，绝对偏移 4",
        check_message_error_(&unknown_field_bytes, TrMessageError::UnknownField, 4usize),
    );

    // 3.2 Sample struct count 不匹配（声明 5 个，schema 为 6 个）。
    let count_bytes = [0x85u8];
    report_check_(
        &mut failed,
        "错误用例 2（Sample struct count 不匹配）：CountMismatch，绝对偏移 1",
        check_message_error_(&count_bytes, TrMessageError::CountMismatch, 1usize),
    );

    // 3.3 Sample 重复字段（id 出现两次）。
    let mut duplicate_field_bytes = vec![0x86u8];
    duplicate_field_bytes.extend(tag_bytes_vec_(SAMPLE_TAGS[0], SAMPLE_TAG_WIDTH));
    duplicate_field_bytes.push(0x07u8);
    duplicate_field_bytes.extend(tag_bytes_vec_(SAMPLE_TAGS[0], SAMPLE_TAG_WIDTH));
    report_check_(
        &mut failed,
        "错误用例 3（Sample 重复字段 tag）：DuplicateField，绝对偏移 8",
        check_message_error_(
            &duplicate_field_bytes,
            TrMessageError::DuplicateField,
            8usize,
        ),
    );

    // 3.4 截断（MP 无 end tag，走设备层 Contract）。
    let truncated_bytes = [0x86u8];
    report_check_(
        &mut failed,
        "错误用例 4（缺字段/截断）：设备层 Contract",
        check_truncated_(&truncated_bytes),
    );

    // 3.5 Sample 缺字段 parser 事件级。
    report_check_(
        &mut failed,
        "错误用例 5（Sample 缺字段，parser 事件级）：MissingField",
        check_parser_missing_field_(),
    );

    // 3.6 未知 variant tag（Kind）。
    let unknown_kind_tag = (0u32..)
        .find(|tag| !KIND_TAGS.contains(tag))
        .expect("一定存在未知 Kind variant tag");
    let mut unknown_variant_bytes = enum_prefix_bytes_();
    unknown_variant_bytes.push(0x92u8);
    unknown_variant_bytes.extend(tag_bytes_vec_(unknown_kind_tag, KIND_TAG_WIDTH));
    report_check_(
        &mut failed,
        "错误用例 6（Kind 未知 variant tag）：UnknownVariant，绝对偏移 31",
        check_message_error_(
            &unknown_variant_bytes,
            TrMessageError::UnknownVariant,
            31usize,
        ),
    );

    // 3.7 Kind union arity 不匹配（声明 1 元，应为 2 元）。
    let mut arity_bytes = enum_prefix_bytes_();
    arity_bytes.push(0x91u8);
    report_check_(
        &mut failed,
        "错误用例 7（Kind union arity 不匹配）：CountMismatch，绝对偏移 26",
        check_message_error_(&arity_bytes, TrMessageError::CountMismatch, 26usize),
    );

    // 3.8 Record 未知字段 tag。
    let unknown_record_tag = (0u32..)
        .find(|tag| !RECORD_TAGS.contains(tag))
        .expect("一定存在未知 Record 字段 tag");
    let mut record_unknown_bytes = enum_prefix_bytes_();
    record_unknown_bytes.push(0x92u8);
    record_unknown_bytes.extend(tag_bytes_vec_(KIND_TAGS[4], KIND_TAG_WIDTH));
    record_unknown_bytes.push(0x83u8);
    record_unknown_bytes.extend(tag_bytes_vec_(unknown_record_tag, RECORD_TAG_WIDTH));
    report_check_(
        &mut failed,
        "错误用例 8（Record 未知字段 tag）：UnknownField，绝对偏移 37",
        check_message_error_(&record_unknown_bytes, TrMessageError::UnknownField, 37usize),
    );

    // 3.9 Record 重复字段（id 出现两次）。
    let mut record_duplicate_bytes = enum_prefix_bytes_();
    record_duplicate_bytes.push(0x92u8);
    record_duplicate_bytes.extend(tag_bytes_vec_(KIND_TAGS[4], KIND_TAG_WIDTH));
    record_duplicate_bytes.push(0x83u8);
    record_duplicate_bytes.extend(tag_bytes_vec_(RECORD_TAGS[0], RECORD_TAG_WIDTH));
    record_duplicate_bytes.push(0x01u8);
    record_duplicate_bytes.extend(tag_bytes_vec_(RECORD_TAGS[0], RECORD_TAG_WIDTH));
    report_check_(
        &mut failed,
        "错误用例 9（Record 重复字段 tag）：DuplicateField，绝对偏移 43",
        check_message_error_(
            &record_duplicate_bytes,
            TrMessageError::DuplicateField,
            43usize,
        ),
    );

    // 3.10 Kind variant tag 宽度错误（u32 位置写 u16 marker 0xcd）。
    let mut kind_width_bytes = enum_prefix_bytes_();
    kind_width_bytes.push(0x92u8);
    kind_width_bytes.extend_from_slice(&[0xcdu8, 0x00u8, 0x00u8]);
    report_check_(
        &mut failed,
        "错误用例 10（Kind variant tag 宽度错误）：token 层 InvalidTag，绝对偏移 26",
        check_mp_error_(&kind_width_bytes, MpDecodeKind::InvalidTag, 26usize),
    );

    // 3.11 enum payload 类型不符（Num payload 位置写 str marker）。
    let mut payload_type_bytes = enum_prefix_bytes_();
    payload_type_bytes.push(0x92u8);
    payload_type_bytes.extend(tag_bytes_vec_(KIND_TAGS[1], KIND_TAG_WIDTH));
    payload_type_bytes.push(0xa1u8);
    report_check_(
        &mut failed,
        "错误用例 11（enum payload 类型不符，字节层）：token 层 InvalidTag，绝对偏移 31",
        check_mp_error_(&payload_type_bytes, MpDecodeKind::InvalidTag, 31usize),
    );

    // 3.12 Record 缺字段 parser 事件级。
    report_check_(
        &mut failed,
        "错误用例 12（Record 缺字段，parser 事件级）：MissingField",
        check_parser_record_missing_field_(),
    );

    // 3.13 Record 字段 payload 字节类型不符（id 位置写 str marker）。
    let mut record_payload_bytes = enum_prefix_bytes_();
    record_payload_bytes.push(0x92u8);
    record_payload_bytes.extend(tag_bytes_vec_(KIND_TAGS[4], KIND_TAG_WIDTH));
    record_payload_bytes.push(0x83u8);
    record_payload_bytes.extend(tag_bytes_vec_(RECORD_TAGS[0], RECORD_TAG_WIDTH));
    record_payload_bytes.push(0xa1u8);
    report_check_(
        &mut failed,
        "错误用例 13（Record 字段 payload 字节类型不符）：token 层 InvalidTag，绝对偏移 37",
        check_mp_error_(&record_payload_bytes, MpDecodeKind::InvalidTag, 37usize),
    );

    // 3.14 Record 字段 payload 类型不符 parser 事件级。
    report_check_(
        &mut failed,
        "错误用例 14（Record 字段 payload 类型不符，parser 事件级）：WrongType",
        check_parser_record_wrong_type_(),
    );

    // ---- P3 新增：mixed TagWidth 系统化错误 ----
    // 3.15 Sample 字段 tag 宽度错误（u16 位置写 u32 marker 0xce）。
    let sample_width_bytes = [0x86u8, 0xceu8, 0x00u8, 0x00u8, 0x00u8, 0x00u8];
    report_check_(
        &mut failed,
        "错误用例 15（Sample 字段 tag 宽度错误）：token 层 InvalidTag，绝对偏移 1",
        check_mp_error_(&sample_width_bytes, MpDecodeKind::InvalidTag, 1usize),
    );

    // 3.16 Inner 字段 tag 宽度错误（u32 位置写 u16 marker 0xcd）。
    let mut inner_width_bytes = nested_inner_prefix_bytes_();
    inner_width_bytes.push(0x82u8); // Inner map(2)
    inner_width_bytes.extend_from_slice(&[0xcdu8, 0x00u8, 0x00u8]);
    report_check_(
        &mut failed,
        "错误用例 16（Inner 字段 tag 宽度错误）：token 层 InvalidTag，绝对偏移 38",
        check_mp_error_(&inner_width_bytes, MpDecodeKind::InvalidTag, 38usize),
    );

    // 3.17 InnerKind variant tag 宽度错误（u32 位置写 u16 marker 0xcd）。
    let mut inner_kind_width_bytes = deep_inner_prefix_bytes_();
    inner_kind_width_bytes.push(0x92u8); // InnerKind union(2)
    inner_kind_width_bytes.extend_from_slice(&[0xcdu8, 0x00u8, 0x00u8]);
    report_check_(
        &mut failed,
        "错误用例 17（InnerKind variant tag 宽度错误）：token 层 InvalidTag，绝对偏移 32",
        check_mp_error_(&inner_kind_width_bytes, MpDecodeKind::InvalidTag, 32usize),
    );

    // ---- P3 新增：深层 schema 错误 ----
    // 3.18 Nested payload map count 不匹配（声明 map(2)，应为 map(1)）。
    let mut nested_count_bytes = enum_prefix_bytes_();
    nested_count_bytes.push(0x92u8);
    nested_count_bytes.extend(tag_bytes_vec_(KIND_TAGS[5], KIND_TAG_WIDTH));
    nested_count_bytes.push(0x82u8);
    report_check_(
        &mut failed,
        "错误用例 18（Nested payload map count 不匹配）：CountMismatch，绝对偏移 32",
        check_message_error_(&nested_count_bytes, TrMessageError::CountMismatch, 32usize),
    );

    // 3.19 Inner count 不匹配（声明 map(3)，应为 map(2)）。
    let mut inner_count_bytes = nested_inner_prefix_bytes_();
    inner_count_bytes.push(0x83u8);
    report_check_(
        &mut failed,
        "错误用例 19（Inner count 不匹配）：CountMismatch，绝对偏移 38",
        check_message_error_(&inner_count_bytes, TrMessageError::CountMismatch, 38usize),
    );

    // 3.20 Inner 未知字段 tag。
    let unknown_inner_tag = (0u32..)
        .find(|tag| !INNER_TAGS.contains(tag))
        .expect("一定存在未知 Inner 字段 tag");
    let mut inner_unknown_bytes = nested_inner_prefix_bytes_();
    inner_unknown_bytes.push(0x82u8);
    inner_unknown_bytes.extend(tag_bytes_vec_(unknown_inner_tag, INNER_TAG_WIDTH));
    report_check_(
        &mut failed,
        "错误用例 20（Inner 未知字段 tag）：UnknownField，绝对偏移 43",
        check_message_error_(&inner_unknown_bytes, TrMessageError::UnknownField, 43usize),
    );

    // 3.21 InnerKind count 不匹配（声明 1 元，应为 2 元）。
    let mut inner_kind_count_bytes = deep_inner_prefix_bytes_();
    inner_kind_count_bytes.push(0x91u8);
    report_check_(
        &mut failed,
        "错误用例 21（InnerKind count 不匹配）：CountMismatch，绝对偏移 32",
        check_message_error_(
            &inner_kind_count_bytes,
            TrMessageError::CountMismatch,
            32usize,
        ),
    );

    // 3.22 InnerKind 未知 variant tag。
    let unknown_inner_kind_tag = (0u32..)
        .find(|tag| !INNER_KIND_TAGS.contains(tag))
        .expect("一定存在未知 InnerKind variant tag");
    let mut inner_kind_unknown_bytes = deep_inner_prefix_bytes_();
    inner_kind_unknown_bytes.push(0x92u8);
    inner_kind_unknown_bytes.extend(tag_bytes_vec_(unknown_inner_kind_tag, INNER_KIND_TAG_WIDTH));
    report_check_(
        &mut failed,
        "错误用例 22（InnerKind 未知 variant tag）：UnknownVariant，绝对偏移 37",
        check_message_error_(
            &inner_kind_unknown_bytes,
            TrMessageError::UnknownVariant,
            37usize,
        ),
    );

    // ---- P3 新增：事件级深层用例 ----
    // 3.23 Nested 缺 Inner.code parser 事件级。
    report_check_(
        &mut failed,
        "错误用例 23（Nested 缺 Inner.code，parser 事件级）：MissingField",
        check_parser_nested_missing_field_(),
    );

    // 3.24 Deep 的 InnerKind 事件级 WrongType。
    report_check_(
        &mut failed,
        "错误用例 24（Deep 的 InnerKind 事件级）：WrongType",
        check_parser_deep_wrong_type_(),
    );

    if failed == 0usize {
        println!("pg probe P3 ok");
    } else {
        println!("[FAIL] 共 {failed} 项未通过");
        std::process::exit(1);
    }
}
