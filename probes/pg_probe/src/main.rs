//! P1 探针：真实 MP 字节层上的 A 风格 parser/generator 组合。
//!
//! 本探针在 `nested_probe` 的 token 层 / 1 字节窗口 / 同步异步驱动基础上验证：
//!
//! - 每类型一个状态机的复合层（`SampleParser` / `SampleGen`），**不预生成动作
//!   计划**：动作由真实 cursor / 状态机逐条产生，ack 驱动 cursor 推进；
//! - 产品机泛型化：`MpMessageDecoder<'a, P>` / `MpMessageEncoder<'a, 'v, G>`，
//!   token 层与 driver 不再感知 `Parser` / `PlanGenerator` 具体类型；
//! - 一个 struct（含字段级 `Vec`、`Vec<Vec<u8>>`）的完整往返；
//! - 字段级 `Vec` 用「count + index/left 计数」收齐，空 Vec 走
//!   `SeqBegin { count: 0 } -> NeedSeqEnd`；
//! - 1 字节窗口下同步 `BufReader` 与真实异步 `abs_buff` 共用同一产品机类型。
//!
//! P1 范围外（后续阶段）：P2 enum、P3 嵌套用户类型 + mixed TagWidth、JSON enum。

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

/// P1 的用户类型：一个 struct + 字段级 `Vec<str>` / `Vec<bin>`。
///
/// 字段顺序固定为 `id, title, payload, tags, blobs`，字段 tag 为 u16
/// （MP MapTag 布局）。私有字段遵循仓库「私有 struct 字段以 `_` 结尾」约定。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sample {
    id_: u64,
    title_: AbsString<Global>,
    payload_: Vec<u8>,
    tags_: Vec<AbsString<Global>>,
    blobs_: Vec<Vec<u8>>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 原语（沿用 nested_probe 版本；与用户类型无关）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    U64,
    String,
    Bytes,
    /// P2 enum 预留：unit variant 的 nil payload。
    #[allow(dead_code)]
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
    /// P2 enum 预留：unit variant 的 nil payload。
    #[allow(dead_code)]
    Null,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenEvent {
    StructBegin {
        count: usize,
    },
    StructEnd,
    SeqBegin {
        count: usize,
    },
    SeqEnd,
    /// P2 enum 预留：enum union 的 variant tag。
    #[allow(dead_code)]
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
    /// 保留的动作：v1 生成物不构造（设计约定；MP token 层用 `NeedField` 合成 end）。
    #[allow(dead_code)]
    NeedStructEnd,
    NeedSeqBegin,
    NeedSeqEnd,
    /// P2 enum 预留：读 union 的 variant tag。
    #[allow(dead_code)]
    NeedVariantTag {
        tag_width: TagWidth,
    },
    NeedField,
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
    /// P2 enum 预留：unit variant 的 nil payload。
    #[allow(dead_code)]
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
    /// P2 enum 预留：写 union 的 variant tag。
    #[allow(dead_code)]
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
enum MessageError {
    UnexpectedToken,
    WrongType,
    UnknownField,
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
    /// [`MessageError`]。
    fn on_event(&mut self, event: TokenEvent) -> Result<DecodeAction, MessageError>;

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
    /// P3 mixed TagWidth 预留：P1 只有 u16 字段。
    #[allow(dead_code)]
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

/// `Sample` 字段 key 的宽度（MP MapTag u16）。
const SAMPLE_TAG_WIDTH: TagWidth = TagWidth::U16;

/// `Sample` 的字段个数。
const SAMPLE_FIELD_COUNT: usize = 5usize;

/// `Sample` 的字段名（声明顺序 = wire 顺序）。
const SAMPLE_FIELDS: [&str; SAMPLE_FIELD_COUNT] = ["id", "title", "payload", "tags", "blobs"];

/// `Sample` 各字段的 tag：FNV-1a 截断到 u16 值域，冲突时追加 salt 重哈希。
const SAMPLE_TAGS: [u32; SAMPLE_FIELD_COUNT] = sample_tags_();

/// 在 const 上下文中计算字段 tag 数组。
///
/// 规则与 nested_probe 的 `resolve_tags_` 一致：先 `fnv1a32(name) & mask`；
/// 若与已占用的 tag 冲突，则对 `name ++ 0x1f ++ salt.to_be_bytes()` 重哈希。
const fn sample_tags_() -> [u32; SAMPLE_FIELD_COUNT] {
    let mask = SAMPLE_TAG_WIDTH.mask_();
    let mut resolved = [0u32; SAMPLE_FIELD_COUNT];
    let mut current = 0usize;
    while current < SAMPLE_FIELD_COUNT {
        let base = fnv1a32_(SAMPLE_FIELDS[current].as_bytes());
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
    TagsEnd,
    BlobsBegin,
    BlobsElem,
    BlobsEnd,
    Done,
}

/// `Sample` 的解码 parser：真实状态机 + 字段级 Vec 的 count/left 收齐。
struct SampleParser {
    state_: SampleDecodeState,
    seen_: [bool; SAMPLE_FIELD_COUNT],
    fields_left_: usize,
    id_: Option<u64>,
    title_: Option<AbsString<Global>>,
    payload_: Option<Vec<u8>>,
    tags_: Vec<AbsString<Global>>,
    tags_left_: usize,
    blobs_: Vec<Vec<u8>>,
    blobs_left_: usize,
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
            tags_left_: 0usize,
            blobs_: Vec::new(),
            blobs_left_: 0usize,
            output_: None,
        }
    }

    /// 字段值完成后的公共收尾：统一回到 `NeedField`。
    ///
    /// MP 无 end tag，token 层在 struct 的 `entries == count` 时用 `NeedField`
    /// 合成 `StructEnd`（`NeedField` 同时接受 key 与 end，符合设计 v1 约定）。
    fn after_value_(&mut self) -> DecodeAction {
        self.state_ = SampleDecodeState::Fields;
        DecodeAction::NeedField
    }

    /// 记录一个已接受的字段 key（重复/超量检查）。
    fn take_field_(&mut self, index: usize) -> Result<(), MessageError> {
        if self.seen_[index] {
            return Err(MessageError::DuplicateField);
        }
        if self.fields_left_ == 0usize {
            return Err(MessageError::UnexpectedToken);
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

    fn on_event(&mut self, event: TokenEvent) -> Result<DecodeAction, MessageError> {
        match (self.state_, event) {
            (SampleDecodeState::Start, TokenEvent::StructBegin { count }) => {
                if count != SAMPLE_FIELD_COUNT {
                    return Err(MessageError::CountMismatch);
                }
                self.fields_left_ = count;
                self.state_ = SampleDecodeState::Fields;
                Ok(DecodeAction::NeedField)
            }
            (SampleDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Tag(tag))) => {
                let Some(index) = sample_field_index_(tag) else {
                    return Err(MessageError::UnknownField);
                };
                self.take_field_(index)?;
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
            (SampleDecodeState::IdValue, TokenEvent::Value { .. }) => Err(MessageError::WrongType),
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
                Err(MessageError::WrongType)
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
                Err(MessageError::WrongType)
            }
            (SampleDecodeState::TagsBegin, TokenEvent::SeqBegin { count }) => {
                self.tags_left_ = count;
                if count == 0usize {
                    self.state_ = SampleDecodeState::TagsEnd;
                    Ok(DecodeAction::NeedSeqEnd)
                } else {
                    self.state_ = SampleDecodeState::TagsElem;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::String,
                    })
                }
            }
            (
                SampleDecodeState::TagsElem,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: Value::String(value),
                },
            ) => {
                self.tags_.push(value);
                self.tags_left_ -= 1usize;
                if self.tags_left_ == 0usize {
                    self.state_ = SampleDecodeState::TagsEnd;
                    Ok(DecodeAction::NeedSeqEnd)
                } else {
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::String,
                    })
                }
            }
            (SampleDecodeState::TagsElem, TokenEvent::Value { .. }) => Err(MessageError::WrongType),
            (SampleDecodeState::TagsEnd, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            (SampleDecodeState::BlobsBegin, TokenEvent::SeqBegin { count }) => {
                self.blobs_left_ = count;
                if count == 0usize {
                    self.state_ = SampleDecodeState::BlobsEnd;
                    Ok(DecodeAction::NeedSeqEnd)
                } else {
                    self.state_ = SampleDecodeState::BlobsElem;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::Bytes,
                    })
                }
            }
            (
                SampleDecodeState::BlobsElem,
                TokenEvent::Value {
                    kind: TokenKind::Bytes,
                    value: Value::Bytes(value),
                },
            ) => {
                self.blobs_.push(value);
                self.blobs_left_ -= 1usize;
                if self.blobs_left_ == 0usize {
                    self.state_ = SampleDecodeState::BlobsEnd;
                    Ok(DecodeAction::NeedSeqEnd)
                } else {
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::Bytes,
                    })
                }
            }
            (SampleDecodeState::BlobsElem, TokenEvent::Value { .. }) => {
                Err(MessageError::WrongType)
            }
            (SampleDecodeState::BlobsEnd, TokenEvent::SeqEnd) => Ok(self.after_value_()),
            (SampleDecodeState::Fields, TokenEvent::StructEnd) => {
                if !self.seen_.iter().all(|seen| *seen) {
                    return Err(MessageError::MissingField);
                }
                if self.fields_left_ != 0usize {
                    return Err(MessageError::MissingField);
                }
                let id = self.id_.take().ok_or(MessageError::MissingField)?;
                let title = self.title_.take().ok_or(MessageError::MissingField)?;
                let payload = self.payload_.take().ok_or(MessageError::MissingField)?;
                let tags = core::mem::take(&mut self.tags_);
                let blobs = core::mem::take(&mut self.blobs_);
                self.output_ = Some(Sample {
                    id_: id,
                    title_: title,
                    payload_: payload,
                    tags_: tags,
                    blobs_: blobs,
                });
                self.state_ = SampleDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(MessageError::UnexpectedToken),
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
    End,
    Done,
}

/// `Sample` 的编码 generator：真实 cursor（字段下标 + 元素下标），不预生成动作。
struct SampleGen<'v> {
    value_: &'v Sample,
    state_: SampleEncodeState,
    cursor_: usize,
    elem_index_: usize,
}

impl<'v> SampleGen<'v> {
    fn new_(value: &'v Sample) -> Self {
        SampleGen {
            value_: value,
            state_: SampleEncodeState::Start,
            cursor_: 0usize,
            elem_index_: 0usize,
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
// 错误
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorKind {
    Mp(MpDecodeKind),
    Message(MessageError),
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
                            self.next_action_(TokenEvent::StructBegin { count }, read)?;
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
                            self.next_action_(TokenEvent::SeqBegin { count }, read)?;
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
                DecodeAction::NeedField => {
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
                                    ErrorKind::Message(MessageError::UnexpectedToken),
                                    read,
                                    self.state_.total_ + read,
                                )
                            })?;
                            let ContainerFrame::Struct { .. } = frame else {
                                return Err(ProbeError::new_(
                                    ErrorKind::Message(MessageError::UnexpectedToken),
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
                                    ErrorKind::Message(MessageError::UnexpectedToken),
                                    read,
                                    self.state_.total_ + read,
                                ));
                            }
                        };
                        self.state_.tag_is_field_ = true;
                        self.state_.active_tag_ = Some(TagDec::new_(key_width));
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
                            ErrorKind::Message(MessageError::UnexpectedToken),
                            read,
                            self.state_.total_ + read,
                        )
                    })?;
                    let ContainerFrame::Struct { count, entries, .. } = frame else {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(MessageError::UnexpectedToken),
                            read,
                            self.state_.total_ + read,
                        ));
                    };
                    if count != entries {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(MessageError::CountMismatch),
                            read,
                            self.state_.total_ + read,
                        ));
                    }
                    self.next_action_(TokenEvent::StructEnd, read)?;
                }
                DecodeAction::NeedSeqEnd => {
                    let frame = self.state_.stack_.pop().ok_or_else(|| {
                        ProbeError::new_(
                            ErrorKind::Message(MessageError::UnexpectedToken),
                            read,
                            self.state_.total_ + read,
                        )
                    })?;
                    let ContainerFrame::Seq { count, entries } = frame else {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(MessageError::UnexpectedToken),
                            read,
                            self.state_.total_ + read,
                        ));
                    };
                    if count != entries {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(MessageError::CountMismatch),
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
// 校验场景（P1 验证）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 构造 u16 宽度的 MP tag 字节序列。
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

/// 校验 wire 形状：Map 头 0x85 + 字段 tag 按固定声明顺序出现。
///
/// Verify the wire shape: a 5-entry MP map followed by field tags in declared
/// order.
///
/// - 手段：编码一个各字段非空的样本，从字节流里按顺序搜索各字段 tag。
/// - 判断：首字节为 0x85，且 5 个字段 tag 的首次出现位置严格递增。
fn check_wire_shape_() -> Result<(), String> {
    let sample = Sample {
        id_: 7u64,
        title_: AbsString::from("hi"),
        payload_: vec![1u8, 2u8],
        tags_: vec![AbsString::from("a")],
        blobs_: vec![Vec::new()],
    };
    let bytes = encode_sync_bytes_(&sample)?;
    if bytes.first().copied() != Some(0x85u8) {
        return Err(format!(
            "struct 头不是 0x85，实际首字节 {:?}",
            bytes.first()
        ));
    }
    let mut cursor = 0usize;
    for (index, tag) in SAMPLE_TAGS.iter().enumerate() {
        let tag_bytes = tag_bytes_vec_(*tag, SAMPLE_TAG_WIDTH);
        let Some(offset) = bytes[cursor..]
            .windows(tag_bytes.len())
            .position(|window| window == tag_bytes.as_slice())
        else {
            return Err(format!("第 {index} 个字段 tag 未按序出现"));
        };
        cursor += offset + tag_bytes.len();
    }
    Ok(())
}

/// 校验一个字节级错误用例的类别与绝对偏移。
///
/// Verify a byte-level error case: message error category and absolute offset.
///
/// - 手段：用 1 字节窗口同步解码给定字节，读取 `ProbeError`。
/// - 判断：`kind_` 等于期望的 `ErrorKind::Message(..)`，`sum_` 等于期望的
///   绝对偏移（累计已消费字节数）。
fn check_message_error_(
    bytes: &[u8],
    expected: MessageError,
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

/// 校验截断字节流走到设备层 `Contract`（窗口契约：EOF 无进展）。
///
/// Verify a truncated stream ends in the device-layer `Contract` error.
///
/// - 手段：只给 Map 头 0x85，随后 EOF；1 字节窗口同步解码。
/// - 判断：返回 `DriveError::Contract`（MP 无 end tag，无法在缺字段时继续）。
fn check_truncated_(bytes: &[u8]) -> Result<(), String> {
    match decode_sync_bytes_(bytes) {
        Err(DriveError::Contract) => Ok(()),
        Ok(sample) => Err(format!("期望截断失败，实际成功：{sample:?}")),
        Err(other) => Err(format!("期望契约错误，实际：{other:?}")),
    }
}

/// 校验缺字段分支（parser 事件级）。
///
/// Verify the `MissingField` branch at the parser event level.
///
/// - 手段：直接向 `SampleParser` 投递 `StructBegin{5}`、前四个字段的
///   key/value（tags 为空 seq），然后投递 `StructEnd`，跳过 blobs 字段。
/// - 判断：`on_event(StructEnd)` 返回 `MessageError::MissingField`。
///
/// 说明：MP 的 struct 结束由 header count 决定（无 end tag），字节层的缺字段
/// 会先被 token 层 `count != entries` 拦截为 `CountMismatch` 或 EOF，因此该
/// 防御分支无法从字节层直接触发，只能事件级验证。
fn check_parser_missing_field_() -> Result<(), String> {
    let mut parser = SampleParser::new_();
    let events = [
        TokenEvent::StructBegin {
            count: SAMPLE_FIELD_COUNT,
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
        TokenEvent::SeqBegin { count: 0usize },
        TokenEvent::SeqEnd,
    ];
    for event in events {
        parser
            .on_event(event)
            .map_err(|err| format!("准备事件流时失败：{err:?}"))?;
    }
    match parser.on_event(TokenEvent::StructEnd) {
        Err(MessageError::MissingField) => Ok(()),
        Err(other) => Err(format!("期望 MissingField，实际 {other:?}")),
        Ok(action) => Err(format!("期望 MissingField，实际成功：{action:?}")),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// main：P1 验证
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn main() {
    let mut failed = 0usize;

    println!("Sample 字段 tag（MP MapTag u16）：{SAMPLE_TAGS:?}");

    // 1. 至少 5 个样本：普通值、tags 空、blobs 空、blobs 含空 bin、多元素。
    let samples = [
        Sample {
            id_: 1u64,
            title_: AbsString::from("hello"),
            payload_: vec![0x01u8, 0x02u8, 0x03u8],
            tags_: vec![AbsString::from("a"), AbsString::from("bb")],
            blobs_: vec![vec![1u8, 2u8], Vec::new()],
        },
        Sample {
            id_: 2u64,
            title_: AbsString::from("tags-empty"),
            payload_: Vec::new(),
            tags_: Vec::new(),
            blobs_: vec![vec![9u8]],
        },
        Sample {
            id_: 3u64,
            title_: AbsString::from("blobs-empty"),
            payload_: Vec::new(),
            tags_: vec![AbsString::from("x")],
            blobs_: Vec::new(),
        },
        Sample {
            id_: 4u64,
            title_: AbsString::from("empty-bin"),
            payload_: Vec::new(),
            tags_: Vec::new(),
            blobs_: vec![Vec::new(), vec![0u8], Vec::new()],
        },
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
        },
        // 回归：16 个元素触发 array16 多字节容器头（0xdc + 2B count），
        // 覆盖「多字节头跨 1 字节窗口」的 token 层状态保留。
        Sample {
            id_: 6u64,
            title_: AbsString::from("many-16"),
            payload_: Vec::new(),
            tags_: (0u32..16u32)
                .map(|index| AbsString::from(format!("t{index}").as_str()))
                .collect(),
            blobs_: vec![Vec::new(); 16usize],
        },
    ];
    for (index, sample) in samples.iter().enumerate() {
        match verify_sample_(sample) {
            Ok(byte_len) => println!(
                "[ok] 样本 {index}：编码 {byte_len} 字节，同步/异步编码一致，\
                 1 字节窗口同步/异步解码往返相等"
            ),
            Err(message) => {
                failed += 1usize;
                println!("[FAIL] 样本 {index}：{message}");
            }
        }
    }

    // 2. wire 形状检查。
    match check_wire_shape_() {
        Ok(()) => println!("[ok] wire 形状：struct 头 0x85 + 5 个字段 tag 按序出现"),
        Err(message) => {
            failed += 1usize;
            println!("[FAIL] wire 形状：{message}");
        }
    }

    // 3. 1 字节窗口错误用例。
    // 3.1 未知字段 tag：Map 头 0x85 + 未知 tag（3 字节），错误偏移 4。
    let unknown_tag = (0u32..=0xffffu32)
        .find(|tag| !SAMPLE_TAGS.contains(tag))
        .expect("u16 值域内一定存在未知 tag");
    let mut unknown_bytes = vec![0x85u8];
    unknown_bytes.extend(tag_bytes_vec_(unknown_tag, SAMPLE_TAG_WIDTH));
    match check_message_error_(&unknown_bytes, MessageError::UnknownField, 4usize) {
        Ok(()) => println!("[ok] 错误用例 1（未知字段 tag）：UnknownField，绝对偏移 4"),
        Err(message) => {
            failed += 1usize;
            println!("[FAIL] 错误用例 1（未知字段 tag）：{message}");
        }
    }

    // 3.2 count 不匹配：Map 头声明 4 个字段，parser 在 Start 直接拒绝，偏移 1。
    let count_bytes = [0x84u8];
    match check_message_error_(&count_bytes, MessageError::CountMismatch, 1usize) {
        Ok(()) => println!("[ok] 错误用例 2（struct count 不匹配）：CountMismatch，绝对偏移 1"),
        Err(message) => {
            failed += 1usize;
            println!("[FAIL] 错误用例 2（struct count 不匹配）：{message}");
        }
    }

    // 3.3 重复字段：id 字段出现两次，偏移 = 头 1 + tag 3 + 值 1 + tag 3 = 8。
    let mut duplicate_bytes = vec![0x85u8];
    duplicate_bytes.extend(tag_bytes_vec_(SAMPLE_TAGS[0], SAMPLE_TAG_WIDTH));
    duplicate_bytes.push(0x07u8);
    duplicate_bytes.extend(tag_bytes_vec_(SAMPLE_TAGS[0], SAMPLE_TAG_WIDTH));
    match check_message_error_(&duplicate_bytes, MessageError::DuplicateField, 8usize) {
        Ok(()) => println!("[ok] 错误用例 3（重复字段 tag）：DuplicateField，绝对偏移 8"),
        Err(message) => {
            failed += 1usize;
            println!("[FAIL] 错误用例 3（重复字段 tag）：{message}");
        }
    }

    // 3.4 缺字段的字节级表现：MP 无 end tag，截断走设备层 Contract。
    let truncated_bytes = [0x85u8];
    match check_truncated_(&truncated_bytes) {
        Ok(()) => println!(
            "[ok] 错误用例 4（缺字段/截断）：设备层 Contract（MP 的 struct 结束由 count 决定）"
        ),
        Err(message) => {
            failed += 1usize;
            println!("[FAIL] 错误用例 4（缺字段/截断）：{message}");
        }
    }

    // 3.5 缺字段的 parser 防御分支：事件级验证 MissingField。
    match check_parser_missing_field_() {
        Ok(()) => println!("[ok] 错误用例 5（缺字段，parser 事件级）：MissingField"),
        Err(message) => {
            failed += 1usize;
            println!("[FAIL] 错误用例 5（缺字段，parser 事件级）：{message}");
        }
    }

    if failed == 0usize {
        println!("pg probe P1 ok");
    } else {
        println!("[FAIL] 共 {failed} 项未通过");
        std::process::exit(1);
    }
}
