//! 嵌套/mixed TagWidth 探针：struct(u16) 包含 enum(u32) + 字段级 Vec<T>。
//!
//! 覆盖：
//! - Outer 的字段 tag = u16，Kind 的 variant/字段 tag = u32；
//! - enum 作为 struct 字段的嵌套值；
//! - struct variant 的嵌套 struct；
//! - 字段级 Vec<u64> / Vec<str> / Vec<[u8]>；
//! - 动作携带 key_width / tag_width；
//! - 1 字节 sync/async 往返。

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
use abs_str::String;
use mp_denco::{
    MpDecodeError, MpDecodeKind, MpEncodeError, MpEncodeKind,
    de::{BytesDecoder, StrDecoder, U64Decoder},
    en::{BytesEncoder, StrEncoder, U64Encoder},
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用户类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Debug, PartialEq, Eq)]
struct Outer {
    id: u64,
    kind: Kind,
    items: Vec<u64>,
    blobs: Vec<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Unit,
    Num(u64),
    Inner {
        name: String<Global>,
        tags: Vec<String<Global>>,
    },
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 原语
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    U64,
    String,
    Bytes,
    Unit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKey {
    Tag(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    U64(u64),
    String(String<Global>),
    Bytes(Vec<u8>),
    Null,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenEvent {
    StructBegin { count: usize },
    StructEnd,
    SeqBegin { count: usize },
    SeqEnd,
    VariantTag(u32),
    FieldKey(FieldKey),
    Value { kind: TokenKind, value: Value },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeAction {
    NeedStructBegin { key_width: TagWidth },
    NeedStructEnd,
    NeedSeqBegin,
    NeedSeqEnd,
    NeedVariantTag { tag_width: TagWidth },
    NeedField,
    NeedValue { kind: TokenKind },
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FieldRef {
    index: usize,
    name: &'static str,
    tag: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ValueRef<'v> {
    U64(u64),
    String(&'v str),
    Bytes(&'v [u8]),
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
    UnknownVariant,
    DuplicateField,
    CountMismatch,
    MissingField,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// schema 与 tag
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

const fn fnv1a32_(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    let mut index = 0usize;
    while index < bytes.len() {
        hash ^= bytes[index] as u32;
        hash = hash.wrapping_mul(0x0100_0193u32);
        index += 1usize;
    }
    hash
}

fn resolve_tags_(width: TagWidth, names: &[&str]) -> Vec<u32> {
    let mask = width.mask_();
    let mut tags: Vec<Option<u32>> = vec![None; names.len()];
    for index in 0..names.len() {
        let name = names[index];
        let mut salt = 0u32;
        loop {
            let candidate = if salt == 0u32 {
                fnv1a32_(name.as_bytes()) & mask
            } else {
                let mut bytes = Vec::with_capacity(name.len() + 5usize);
                bytes.extend_from_slice(name.as_bytes());
                bytes.push(0x1fu8);
                bytes.extend_from_slice(&salt.to_be_bytes());
                fnv1a32_(&bytes) & mask
            };
            if tags.iter().flatten().all(|tag| *tag != candidate) {
                tags[index] = Some(candidate);
                break;
            }
            salt += 1u32;
        }
    }
    tags.into_iter().map(|tag| tag.expect("tag")).collect()
}

const OUTER_FIELDS: [&str; 4] = ["id", "kind", "items", "blobs"];
const KIND_VARIANTS: [&str; 3] = ["Unit", "Num", "Inner"];
const INNER_FIELDS: [&str; 2] = ["name", "tags"];

#[derive(Clone)]
struct Schema {
    outer_width: TagWidth,
    kind_width: TagWidth,
    outer_tags: Vec<u32>,
    kind_tags: Vec<u32>,
    inner_tags: Vec<u32>,
}

impl Schema {
    fn new_(outer_width: TagWidth, kind_width: TagWidth) -> Self {
        Schema {
            outer_width,
            kind_width,
            outer_tags: resolve_tags_(outer_width, &OUTER_FIELDS),
            kind_tags: resolve_tags_(kind_width, &KIND_VARIANTS),
            inner_tags: resolve_tags_(kind_width, &INNER_FIELDS),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：Outer/Kind parser
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Start,
    OuterField,
    IdValue,
    KindValue,
    KindTag,
    KindUnit,
    KindNum,
    InnerStart,
    InnerField,
    InnerName,
    InnerTagsStart,
    InnerTagsElem,
    InnerTagsEnd,
    InnerEnd,
    KindEnd,
    ItemsStart,
    ItemsElem,
    ItemsEnd,
    BlobsStart,
    BlobsElem,
    BlobsEnd,
    OuterEnd,
    Done,
}

struct Parser {
    schema: Schema,
    state: State,
    seen_outer: [bool; 4],
    seen_inner: [bool; 2],
    id: Option<u64>,
    kind: Option<Kind>,
    items: Vec<u64>,
    blobs: Vec<Vec<u8>>,
    variant: Option<usize>,
    name: Option<String<Global>>,
    tags: Vec<String<Global>>,
    seq_count: usize,
}

impl Parser {
    fn new_(schema: Schema) -> Self {
        Parser {
            schema,
            state: State::Start,
            seen_outer: [false; 4],
            seen_inner: [false; 2],
            id: None,
            kind: None,
            items: Vec::new(),
            blobs: Vec::new(),
            variant: None,
            name: None,
            tags: Vec::new(),
            seq_count: 0usize,
        }
    }

    fn start_(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: self.schema.outer_width,
        }
    }

    fn action_(&self) -> DecodeAction {
        match self.state {
            State::Start => DecodeAction::NeedStructBegin {
                key_width: self.schema.outer_width,
            },
            State::OuterField => DecodeAction::NeedField,
            State::IdValue => DecodeAction::NeedValue {
                kind: TokenKind::U64,
            },
            State::KindValue => DecodeAction::NeedSeqBegin,
            State::KindTag => DecodeAction::NeedVariantTag {
                tag_width: self.schema.kind_width,
            },
            State::KindUnit => DecodeAction::NeedValue {
                kind: TokenKind::Unit,
            },
            State::KindNum => DecodeAction::NeedValue {
                kind: TokenKind::U64,
            },
            State::InnerStart => DecodeAction::NeedStructBegin {
                key_width: self.schema.kind_width,
            },
            State::InnerField => DecodeAction::NeedField,
            State::InnerName => DecodeAction::NeedValue {
                kind: TokenKind::String,
            },
            State::InnerTagsStart => DecodeAction::NeedSeqBegin,
            State::InnerTagsElem => DecodeAction::NeedValue {
                kind: TokenKind::String,
            },
            State::InnerTagsEnd => DecodeAction::NeedSeqEnd,
            State::InnerEnd => DecodeAction::NeedStructEnd,
            State::KindEnd => DecodeAction::NeedSeqEnd,
            State::ItemsStart => DecodeAction::NeedSeqBegin,
            State::ItemsElem => DecodeAction::NeedValue {
                kind: TokenKind::U64,
            },
            State::ItemsEnd => DecodeAction::NeedSeqEnd,
            State::BlobsStart => DecodeAction::NeedSeqBegin,
            State::BlobsElem => DecodeAction::NeedValue {
                kind: TokenKind::Bytes,
            },
            State::BlobsEnd => DecodeAction::NeedSeqEnd,
            State::OuterEnd => DecodeAction::NeedStructEnd,
            State::Done => DecodeAction::Done,
        }
    }

    fn on_event_(&mut self, event: TokenEvent) -> Result<DecodeAction, MessageError> {
        match event {
            TokenEvent::StructBegin { count } => match self.state {
                State::Start => {
                    if count != 4usize {
                        return Err(MessageError::CountMismatch);
                    }
                    self.state = State::OuterField;
                }
                State::InnerStart => {
                    if count != 2usize {
                        return Err(MessageError::CountMismatch);
                    }
                    self.state = State::InnerField;
                }
                _ => return Err(MessageError::UnexpectedToken),
            },
            TokenEvent::StructEnd => match self.state {
                State::InnerEnd => {
                    if !self.seen_inner.iter().all(|seen| *seen) {
                        return Err(MessageError::MissingField);
                    }
                    let name = self.name.take().ok_or(MessageError::MissingField)?;
                    let tags = core::mem::take(&mut self.tags);
                    self.kind = Some(Kind::Inner { name, tags });
                    self.state = State::KindEnd;
                }
                State::OuterEnd => {
                    if !self.seen_outer.iter().all(|seen| *seen) {
                        return Err(MessageError::MissingField);
                    }
                    self.state = State::Done;
                }
                _ => return Err(MessageError::UnexpectedToken),
            },
            TokenEvent::SeqBegin { count } => match self.state {
                State::KindValue => {
                    if count != 2usize {
                        return Err(MessageError::CountMismatch);
                    }
                    self.state = State::KindTag;
                }
                State::InnerTagsStart => {
                    self.seq_count = count;
                    self.state = if count == 0usize {
                        State::InnerTagsEnd
                    } else {
                        State::InnerTagsElem
                    };
                }
                State::ItemsStart => {
                    self.seq_count = count;
                    self.state = if count == 0usize {
                        State::ItemsEnd
                    } else {
                        State::ItemsElem
                    };
                }
                State::BlobsStart => {
                    self.seq_count = count;
                    self.state = if count == 0usize {
                        State::BlobsEnd
                    } else {
                        State::BlobsElem
                    };
                }
                _ => return Err(MessageError::UnexpectedToken),
            },
            TokenEvent::SeqEnd => match self.state {
                State::KindEnd => {
                    self.state = State::OuterField;
                }
                State::InnerTagsEnd => {
                    self.state = State::InnerEnd;
                }
                State::ItemsEnd => {
                    self.state = State::OuterField;
                }
                State::BlobsEnd => {
                    self.state = State::OuterEnd;
                }
                _ => return Err(MessageError::UnexpectedToken),
            },
            TokenEvent::VariantTag(tag) => {
                if self.state != State::KindTag {
                    return Err(MessageError::UnexpectedToken);
                }
                let Some(variant) = self
                    .schema
                    .kind_tags
                    .iter()
                    .position(|candidate| *candidate == tag)
                else {
                    return Err(MessageError::UnknownVariant);
                };
                self.variant = Some(variant);
                self.state = match variant {
                    0usize => State::KindUnit,
                    1usize => State::KindNum,
                    _ => State::InnerStart,
                };
            }
            TokenEvent::FieldKey(FieldKey::Tag(tag)) => match self.state {
                State::OuterField => {
                    let Some(field) = self
                        .schema
                        .outer_tags
                        .iter()
                        .position(|candidate| *candidate == tag)
                    else {
                        return Err(MessageError::UnknownField);
                    };
                    if self.seen_outer[field] {
                        return Err(MessageError::DuplicateField);
                    }
                    self.seen_outer[field] = true;
                    self.state = match field {
                        0usize => State::IdValue,
                        1usize => State::KindValue,
                        2usize => State::ItemsStart,
                        _ => State::BlobsStart,
                    };
                }
                State::InnerField => {
                    let Some(field) = self
                        .schema
                        .inner_tags
                        .iter()
                        .position(|candidate| *candidate == tag)
                    else {
                        return Err(MessageError::UnknownField);
                    };
                    if self.seen_inner[field] {
                        return Err(MessageError::DuplicateField);
                    }
                    self.seen_inner[field] = true;
                    self.state = match field {
                        0usize => State::InnerName,
                        _ => State::InnerTagsStart,
                    };
                }
                _ => return Err(MessageError::UnexpectedToken),
            },
            TokenEvent::Value { kind, value } => match (self.state, kind, value) {
                (State::IdValue, TokenKind::U64, Value::U64(value)) => {
                    self.id = Some(value);
                    self.state = State::OuterField;
                }
                (State::KindUnit, TokenKind::Unit, Value::Null) => {
                    self.kind = Some(Kind::Unit);
                    self.state = State::KindEnd;
                }
                (State::KindNum, TokenKind::U64, Value::U64(value)) => {
                    self.kind = Some(Kind::Num(value));
                    self.state = State::KindEnd;
                }
                (State::InnerName, TokenKind::String, Value::String(value)) => {
                    self.name = Some(value);
                    self.state = State::InnerField;
                }
                (State::InnerTagsElem, TokenKind::String, Value::String(value)) => {
                    self.tags.push(value);
                    if self.tags.len() == self.seq_count {
                        self.state = State::InnerTagsEnd;
                    }
                }
                (State::ItemsElem, TokenKind::U64, Value::U64(value)) => {
                    self.items.push(value);
                    if self.items.len() == self.seq_count {
                        self.state = State::ItemsEnd;
                    }
                }
                (State::BlobsElem, TokenKind::Bytes, Value::Bytes(value)) => {
                    self.blobs.push(value);
                    if self.blobs.len() == self.seq_count {
                        self.state = State::BlobsEnd;
                    }
                }
                _ => return Err(MessageError::WrongType),
            },
        }
        Ok(self.action_())
    }

    #[allow(clippy::result_large_err)]
    fn finish_(mut self) -> Result<Outer, Self> {
        if self.state != State::Done {
            return Err(self);
        }
        if self.id.is_none() || self.kind.is_none() {
            return Err(self);
        }
        Ok(Outer {
            id: self.id.expect("id 已检查"),
            kind: self.kind.take().expect("kind 已检查"),
            items: self.items,
            blobs: self.blobs,
        })
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码计划
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct PlanGenerator<'v> {
    plan: Vec<EncodeAction<'v>>,
    index: usize,
}

impl<'v> PlanGenerator<'v> {
    fn new_(outer: &'v Outer, schema: &Schema) -> Self {
        let mut plan = Vec::new();
        build_plan_(outer, schema, &mut plan);
        PlanGenerator {
            plan,
            index: 0usize,
        }
    }

    fn next_(&mut self) -> EncodeAction<'v> {
        self.plan
            .get(self.index)
            .cloned()
            .unwrap_or(EncodeAction::Done)
    }

    fn ack_(&mut self, _ack: EncodeAck) {
        self.index += 1usize;
    }
}

fn field_ref_(index: usize, name: &'static str, tag: u32) -> FieldRef {
    FieldRef { index, name, tag }
}

fn build_plan_<'v>(outer: &'v Outer, schema: &Schema, plan: &mut Vec<EncodeAction<'v>>) {
    let outer_width = schema.outer_width;
    plan.push(EncodeAction::WriteStructBegin {
        count: 4usize,
        key_width: outer_width,
    });
    plan.push(EncodeAction::WriteField {
        field: field_ref_(0usize, OUTER_FIELDS[0], schema.outer_tags[0]),
        key_width: outer_width,
        kind: TokenKind::U64,
        value: ValueRef::U64(outer.id),
    });
    plan.push(EncodeAction::WriteFieldBegin {
        field: field_ref_(1usize, OUTER_FIELDS[1], schema.outer_tags[1]),
        key_width: outer_width,
    });
    plan.push(EncodeAction::WriteSeqBegin { count: 2usize });
    let variant = match &outer.kind {
        Kind::Unit => 0usize,
        Kind::Num(_) => 1usize,
        Kind::Inner { .. } => 2usize,
    };
    plan.push(EncodeAction::WriteVariantTag {
        tag: schema.kind_tags[variant],
        width: schema.kind_width,
    });
    match &outer.kind {
        Kind::Unit => plan.push(EncodeAction::WriteValue {
            kind: TokenKind::Unit,
            value: ValueRef::Null,
        }),
        Kind::Num(value) => plan.push(EncodeAction::WriteValue {
            kind: TokenKind::U64,
            value: ValueRef::U64(*value),
        }),
        Kind::Inner { name, tags } => {
            let inner_width = schema.kind_width;
            plan.push(EncodeAction::WriteStructBegin {
                count: 2usize,
                key_width: inner_width,
            });
            plan.push(EncodeAction::WriteField {
                field: field_ref_(0usize, INNER_FIELDS[0], schema.inner_tags[0]),
                key_width: inner_width,
                kind: TokenKind::String,
                value: ValueRef::String(name),
            });
            plan.push(EncodeAction::WriteFieldBegin {
                field: field_ref_(1usize, INNER_FIELDS[1], schema.inner_tags[1]),
                key_width: inner_width,
            });
            plan.push(EncodeAction::WriteSeqBegin { count: tags.len() });
            for tag in tags {
                plan.push(EncodeAction::WriteValue {
                    kind: TokenKind::String,
                    value: ValueRef::String(tag),
                });
            }
            plan.push(EncodeAction::WriteSeqEnd);
            plan.push(EncodeAction::WriteFieldEnd);
            plan.push(EncodeAction::WriteStructEnd);
        }
    }
    plan.push(EncodeAction::WriteSeqEnd);
    plan.push(EncodeAction::WriteFieldEnd);

    plan.push(EncodeAction::WriteFieldBegin {
        field: field_ref_(2usize, OUTER_FIELDS[2], schema.outer_tags[2]),
        key_width: outer_width,
    });
    plan.push(EncodeAction::WriteSeqBegin {
        count: outer.items.len(),
    });
    for item in &outer.items {
        plan.push(EncodeAction::WriteValue {
            kind: TokenKind::U64,
            value: ValueRef::U64(*item),
        });
    }
    plan.push(EncodeAction::WriteSeqEnd);
    plan.push(EncodeAction::WriteFieldEnd);

    plan.push(EncodeAction::WriteFieldBegin {
        field: field_ref_(3usize, OUTER_FIELDS[3], schema.outer_tags[3]),
        key_width: outer_width,
    });
    plan.push(EncodeAction::WriteSeqBegin {
        count: outer.blobs.len(),
    });
    for blob in &outer.blobs {
        plan.push(EncodeAction::WriteValue {
            kind: TokenKind::Bytes,
            value: ValueRef::Bytes(blob.as_slice()),
        });
    }
    plan.push(EncodeAction::WriteSeqEnd);
    plan.push(EncodeAction::WriteFieldEnd);
    plan.push(EncodeAction::WriteStructEnd);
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
    kind: ErrorKind,
    read: usize,
    sum: usize,
}

impl ProbeError {
    fn new_(kind: ErrorKind, read: usize, sum: usize) -> Self {
        ProbeError { kind, read, sum }
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "nested 产品机错误（{:?}），本次读取 {}，累计 {} 字节",
            self.kind, self.read, self.sum
        )
    }
}

impl core::error::Error for ProbeError {}

impl TrDecodeError for ProbeError {
    fn read(&self) -> usize {
        self.read
    }

    fn sum(&self) -> usize {
        self.sum
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EncodeProbeError {
    kind: MpEncodeKind,
    written: usize,
    sum: usize,
}

impl EncodeProbeError {
    fn new_(kind: MpEncodeKind, written: usize, sum: usize) -> Self {
        EncodeProbeError { kind, written, sum }
    }
}

impl fmt::Display for EncodeProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "nested 编码产品机错误（{:?}），本次写入 {}，累计 {} 字节",
            self.kind, self.written, self.sum
        )
    }
}

impl core::error::Error for EncodeProbeError {}

impl TrEncodeError for EncodeProbeError {
    fn written(&self) -> usize {
        self.written
    }

    fn sum(&self) -> usize {
        self.sum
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
    kind: ContainerKind,
    stage: u8,
    pos: usize,
    buf: [u8; 4usize],
}

impl ContainerHeaderDec {
    fn new_(kind: ContainerKind) -> Self {
        ContainerHeaderDec {
            kind,
            stage: 0u8,
            pos: 0usize,
            buf: [0u8; 4usize],
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<HeaderStatus, ProbeError> {
        let mut read = 0usize;
        loop {
            if self.stage == 0u8 {
                let Some(&tag) = rx.get(read) else {
                    return Ok(HeaderStatus::Progress {
                        read,
                        needed: 1usize,
                    });
                };
                read += 1usize;
                match (self.kind, tag) {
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
                        self.stage = 2u8;
                    }
                    (ContainerKind::Array, 0xddu8) | (ContainerKind::Map, 0xdfu8) => {
                        self.stage = 4u8;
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
                let width = self.stage as usize;
                while read < rx.len() && self.pos < width {
                    self.buf[self.pos] = rx[read];
                    self.pos += 1usize;
                    read += 1usize;
                }
                if self.pos < width {
                    return Ok(HeaderStatus::Progress {
                        read,
                        needed: width - self.pos,
                    });
                }
                let count = if width == 2usize {
                    u16::from_be_bytes([self.buf[0], self.buf[1]]) as usize
                } else {
                    u32::from_be_bytes(self.buf) as usize
                };
                return Ok(HeaderStatus::Done { read, count });
            }
        }
    }
}

struct TagDec {
    width: TagWidth,
    marker_done: bool,
    pos: usize,
    buf: [u8; 4usize],
}

impl TagDec {
    fn new_(width: TagWidth) -> Self {
        TagDec {
            width,
            marker_done: false,
            pos: 0usize,
            buf: [0u8; 4usize],
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TagStatus, ProbeError> {
        let mut read = 0usize;
        let expected = match self.width {
            TagWidth::U16 => 0xcdu8,
            TagWidth::U32 => 0xceu8,
        };
        if !self.marker_done {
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
            self.marker_done = true;
            read = 1usize;
        }
        let width = self.width.bytes_();
        while read < rx.len() && self.pos < width {
            self.buf[self.pos] = rx[read];
            self.pos += 1usize;
            read += 1usize;
        }
        if self.pos < width {
            return Ok(TagStatus::Progress {
                read,
                needed: width - self.pos,
            });
        }
        let tag = if width == 2usize {
            u16::from_be_bytes([self.buf[0], self.buf[1]]) as u32
        } else {
            u32::from_be_bytes(self.buf)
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
    Str(String<Global>),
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
    stack: Vec<ContainerFrame>,
    active_tag: Option<TagDec>,
    tag_is_field: bool,
    active_value: Option<LeafDecoder>,
    total: usize,
}

struct NestedDecoder<'a> {
    parser: &'a mut Parser,
    state: &'a mut DecodeState,
    action: DecodeAction,
}

impl NestedDecoder<'_> {
    fn progress_(&mut self, read: usize, needed: usize) -> DecodeMachineStatus {
        self.state.total += read;
        DecodeMachineStatus::Progress { read, needed }
    }

    fn parent_is_seq_(&self) -> bool {
        matches!(self.state.stack.last(), Some(ContainerFrame::Seq { .. }))
    }

    fn consume_element_(&mut self) {
        if let Some(ContainerFrame::Seq { entries, .. }) = self.state.stack.last_mut() {
            *entries += 1usize;
        }
    }

    fn consume_key_(&mut self) {
        if let Some(ContainerFrame::Struct { entries, .. }) = self.state.stack.last_mut() {
            *entries += 1usize;
        }
    }

    fn next_action_(&mut self, event: TokenEvent, read: usize) -> Result<(), ProbeError> {
        self.action = self.parser.on_event_(event).map_err(|err| {
            ProbeError::new_(ErrorKind::Message(err), read, self.state.total + read)
        })?;
        Ok(())
    }
}

impl TrDecodeMachine for NestedDecoder<'_> {
    type Error = ProbeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        loop {
            if self.state.active_value.is_some() {
                let status = {
                    let decoder = self.state.active_value.as_mut().expect("value 存在");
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
                        let decoder = self.state.active_value.take().expect("value 存在");
                        let output = match decoder.take_output_() {
                            Ok(output) => output,
                            Err(decoder) => {
                                self.state.active_value = Some(decoder);
                                return Err(ProbeError::new_(
                                    ErrorKind::Mp(MpDecodeKind::InvalidTag),
                                    read,
                                    self.state.total + read,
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
                            self.state.total + read + value_read,
                        ));
                    }
                }
                continue;
            }
            if self.state.active_tag.is_some() {
                let status = {
                    let decoder = self.state.active_tag.as_mut().expect("tag 存在");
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
                        self.state.active_tag = None;
                        let is_field = self.state.tag_is_field;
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
                            err.kind,
                            read + err.read,
                            self.state.total + read + err.read,
                        ));
                    }
                }
                continue;
            }
            match self.action {
                DecodeAction::NeedStructBegin { key_width } => {
                    let mut decoder = ContainerHeaderDec::new_(ContainerKind::Map);
                    match decoder.feed_(&rx[read..]) {
                        Ok(HeaderStatus::Progress {
                            read: header_read,
                            needed,
                        }) => {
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
                            self.state.stack.push(ContainerFrame::Struct {
                                count,
                                entries: 0usize,
                                key_width,
                            });
                            self.next_action_(TokenEvent::StructBegin { count }, read)?;
                        }
                        Err(err) => {
                            return Err(ProbeError::new_(
                                err.kind,
                                read + err.read,
                                self.state.total + read + err.read,
                            ));
                        }
                    }
                }
                DecodeAction::NeedSeqBegin => {
                    let mut decoder = ContainerHeaderDec::new_(ContainerKind::Array);
                    match decoder.feed_(&rx[read..]) {
                        Ok(HeaderStatus::Progress {
                            read: header_read,
                            needed,
                        }) => {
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
                            self.state.stack.push(ContainerFrame::Seq {
                                count,
                                entries: 0usize,
                            });
                            self.next_action_(TokenEvent::SeqBegin { count }, read)?;
                        }
                        Err(err) => {
                            return Err(ProbeError::new_(
                                err.kind,
                                read + err.read,
                                self.state.total + read + err.read,
                            ));
                        }
                    }
                }
                DecodeAction::NeedVariantTag { tag_width } => {
                    if self.state.active_tag.is_none() {
                        self.state.tag_is_field = false;
                        self.state.active_tag = Some(TagDec::new_(tag_width));
                    }
                }
                DecodeAction::NeedField => {
                    if self.state.active_tag.is_none() {
                        let key_width = match self.state.stack.last() {
                            Some(ContainerFrame::Struct { key_width, .. }) => *key_width,
                            _ => {
                                return Err(ProbeError::new_(
                                    ErrorKind::Message(MessageError::UnexpectedToken),
                                    read,
                                    self.state.total + read,
                                ));
                            }
                        };
                        self.state.tag_is_field = true;
                        self.state.active_tag = Some(TagDec::new_(key_width));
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
                                self.state.total + read,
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
                        self.state.active_value = Some(LeafDecoder::new_for_(kind));
                    }
                }
                DecodeAction::NeedStructEnd => {
                    let frame = self.state.stack.pop().ok_or_else(|| {
                        ProbeError::new_(
                            ErrorKind::Message(MessageError::UnexpectedToken),
                            read,
                            self.state.total + read,
                        )
                    })?;
                    let ContainerFrame::Struct { count, entries, .. } = frame else {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(MessageError::UnexpectedToken),
                            read,
                            self.state.total + read,
                        ));
                    };
                    if count != entries {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(MessageError::CountMismatch),
                            read,
                            self.state.total + read,
                        ));
                    }
                    self.next_action_(TokenEvent::StructEnd, read)?;
                }
                DecodeAction::NeedSeqEnd => {
                    let frame = self.state.stack.pop().ok_or_else(|| {
                        ProbeError::new_(
                            ErrorKind::Message(MessageError::UnexpectedToken),
                            read,
                            self.state.total + read,
                        )
                    })?;
                    let ContainerFrame::Seq { count, entries } = frame else {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(MessageError::UnexpectedToken),
                            read,
                            self.state.total + read,
                        ));
                    };
                    if count != entries {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(MessageError::CountMismatch),
                            read,
                            self.state.total + read,
                        ));
                    }
                    self.next_action_(TokenEvent::SeqEnd, read)?;
                }
                DecodeAction::Done => {
                    self.state.total += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.state.total,
                    });
                }
            }
        }
    }
}

struct NestedDecoderWrap {
    parser: Parser,
    state: DecodeState,
}

impl NestedDecoderWrap {
    fn new_(schema: Schema) -> Self {
        let parser = Parser::new_(schema);
        let state = DecodeState {
            stack: Vec::new(),
            active_tag: None,
            tag_is_field: false,
            active_value: None,
            total: 0usize,
        };
        NestedDecoderWrap { parser, state }
    }
}

impl TrDecoder<Outer> for NestedDecoderWrap {
    type Error = ProbeError;
    type Machine<'a> = NestedDecoder<'a>;
    type Output = Outer;

    fn machine(&mut self) -> Self::Machine<'_> {
        let action = self.parser.start_();
        NestedDecoder {
            parser: &mut self.parser,
            state: &mut self.state,
            action,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        let NestedDecoderWrap { parser, state } = self;
        match parser.finish_() {
            Ok(outer) => Ok(outer),
            Err(parser) => Err(NestedDecoderWrap { parser, state }),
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
    kind: MpEncodeKind,
    written: usize,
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
    bytes: [u8; 5usize],
    len: usize,
    pos: usize,
}

impl BytesWriter {
    fn new_(bytes: [u8; 5usize], len: usize) -> Self {
        BytesWriter {
            bytes,
            len,
            pos: 0usize,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> EncodeTokenStatus {
        if self.pos == self.len {
            return EncodeTokenStatus::Done { written: 0usize };
        }
        if tx.is_empty() {
            return EncodeTokenStatus::Progress {
                written: 0usize,
                needed: self.len - self.pos,
            };
        }
        let take = (self.len - self.pos).min(tx.len());
        tx[..take].copy_from_slice(&self.bytes[self.pos..self.pos + take]);
        self.pos += take;
        if self.pos == self.len {
            EncodeTokenStatus::Done { written: take }
        } else {
            EncodeTokenStatus::Progress {
                written: take,
                needed: self.len - self.pos,
            }
        }
    }
}

enum LeafEncoder<'v> {
    U64(U64Encoder),
    Str(StrEncoder<'v>),
    Bytes(BytesEncoder<'v>),
    Nil { pos: usize },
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
            (TokenKind::Unit, _) => LeafEncoder::Nil { pos: 0usize },
            _ => panic!("kind 与 value 不一致"),
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        match self {
            LeafEncoder::U64(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Str(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Bytes(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Nil { pos } => {
                if *pos == 0usize {
                    if tx.is_empty() {
                        return Ok(EncodeMachineStatus::Progress {
                            written: 0usize,
                            needed: 1usize,
                        });
                    }
                    tx[0] = 0xc0u8;
                    *pos = 1usize;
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
        field: FieldRef,
        key_width: TagWidth,
        kind: TokenKind,
        value: ValueRef<'v>,
        tag: Option<BytesWriter>,
        leaf: Option<LeafEncoder<'v>>,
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
                    kind: err.kind(),
                    written: err.written(),
                }),
            },
            ActionWriter::Field {
                field,
                key_width,
                kind,
                value,
                tag,
                leaf,
            } => {
                let mut written = 0usize;
                if tag.is_none() {
                    let (bytes, len) = tag_bytes_(field.tag, *key_width);
                    *tag = Some(BytesWriter::new_(bytes, len));
                }
                match tag.as_mut().expect("tag 存在").feed_(&mut tx[written..]) {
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
                if leaf.is_none() {
                    *leaf = Some(LeafEncoder::new_(*kind, *value));
                }
                match leaf.as_mut().expect("leaf 存在").feed_(&mut tx[written..]) {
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
                        kind: err.kind(),
                        written: written + err.written(),
                    }),
                }
            }
            ActionWriter::Noop => Ok(EncodeTokenStatus::Done { written: 0usize }),
        }
    }
}

struct EncodeState<'v> {
    active: Option<(ActionWriter<'v>, EncodeAck)>,
    total: usize,
}

struct NestedEncoderMachine<'a, 'v> {
    generator: &'a mut PlanGenerator<'v>,
    state: &'a mut EncodeState<'v>,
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
            let (bytes, len) = tag_bytes_(field.tag, key_width);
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
                field,
                key_width,
                kind,
                value,
                tag: None,
                leaf: None,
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

impl<'v> TrEncodeMachine for NestedEncoderMachine<'_, 'v> {
    type Error = EncodeProbeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let mut written = 0usize;
        loop {
            if self.state.active.is_some() {
                let status = {
                    let (writer, _) = self.state.active.as_mut().expect("active 存在");
                    writer.feed_(&mut tx[written..])
                };
                match status {
                    Ok(EncodeTokenStatus::Progress {
                        written: token_written,
                        needed,
                    }) => {
                        written += token_written;
                        self.state.total += written;
                        return Ok(EncodeMachineStatus::Progress { written, needed });
                    }
                    Ok(EncodeTokenStatus::Done {
                        written: token_written,
                    }) => {
                        written += token_written;
                        let (_, ack) = self.state.active.take().expect("active 存在");
                        self.generator.ack_(ack);
                    }
                    Err(err) => {
                        return Err(EncodeProbeError::new_(
                            err.kind,
                            written + err.written,
                            self.state.total + written + err.written,
                        ));
                    }
                }
                continue;
            }
            match self.generator.next_() {
                EncodeAction::Done => {
                    self.state.total += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: self.state.total,
                    });
                }
                action => {
                    let (writer, ack) = make_writer_(action);
                    self.state.active = Some((writer, ack));
                }
            }
        }
    }
}

struct NestedEncoder<'v> {
    generator: PlanGenerator<'v>,
    state: EncodeState<'v>,
}

impl<'v> NestedEncoder<'v> {
    fn new_(outer: &'v Outer, schema: &Schema) -> Self {
        NestedEncoder {
            generator: PlanGenerator::new_(outer, schema),
            state: EncodeState {
                active: None,
                total: 0usize,
            },
        }
    }
}

impl<'v> TrEncoder<Outer> for NestedEncoder<'v> {
    type Error = EncodeProbeError;
    type Machine<'a>
        = NestedEncoderMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        NestedEncoderMachine {
            generator: &mut self.generator,
            state: &mut self.state,
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动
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

fn decode_sync_bytes_(bytes: &[u8], schema: Schema) -> Result<Outer, ProbeError> {
    let mut reader = std::io::BufReader::with_capacity(1usize, bytes);
    match decode_sync_impl_(NestedDecoderWrap::new_(schema), &mut reader) {
        Ok(outer) => Ok(outer),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("同步解码出现设备/契约错误：{other:?}"),
    }
}

fn decode_async_bytes_(bytes: &[u8], schema: Schema) -> Result<Outer, ProbeError> {
    let mut reader = SliceBuffRead::new(bytes);
    match block_on_(decode_async_impl_(
        NestedDecoderWrap::new_(schema),
        &mut reader,
        NonCancellableToken::new(),
    )) {
        Ok(outer) => Ok(outer),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("异步解码出现设备/契约错误：{other:?}"),
    }
}

fn encode_sync_bytes_(outer: &Outer, schema: &Schema) -> Vec<u8> {
    let mut encoder = NestedEncoder::new_(outer, schema);
    let mut out = Vec::new();
    encode_sync_impl_(&mut encoder, &mut out).unwrap_or_else(|err| panic!("同步编码失败：{err}"));
    out
}

fn encode_async_bytes_(outer: &Outer, schema: &Schema) -> Vec<u8> {
    let mut encoder = NestedEncoder::new_(outer, schema);
    let mut buf = [0u8; 512usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(encode_async_impl_(
        &mut encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("异步编码失败：{err}"));
    buf[..sum].to_vec()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 场景
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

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

fn assert_roundtrip_(outer: &Outer, schema: &Schema) {
    let sync_bytes = encode_sync_bytes_(outer, schema);
    let async_bytes = encode_async_bytes_(outer, schema);
    assert_eq!(sync_bytes, async_bytes, "同步/异步编码字节不同");
    let sync_out = decode_sync_bytes_(&sync_bytes, (*schema).clone()).expect("同步解码");
    let async_out = decode_async_bytes_(&sync_bytes, (*schema).clone()).expect("异步解码");
    assert_eq!(sync_out, *outer, "同步解码结果不符");
    assert_eq!(async_out, *outer, "异步解码结果不符");
}

fn main() {
    let schema = Schema::new_(TagWidth::U16, TagWidth::U32);

    // 1. mixed TagWidth 的 tag 值。
    assert_eq!(schema.outer_tags.len(), 4usize);
    assert_eq!(schema.kind_tags.len(), 3usize);
    assert_eq!(schema.inner_tags.len(), 2usize);
    println!(
        "outer u16 tags = {:?}, kind u32 tags = {:?}, inner u32 tags = {:?}",
        schema.outer_tags, schema.kind_tags, schema.inner_tags
    );

    // 2. 嵌套 enum / struct / 字段级 Vec 的 1 字节 sync/async 往返。
    let samples = [
        Outer {
            id: 7u64,
            kind: Kind::Unit,
            items: vec![1u64, 2u64],
            blobs: vec![vec![1u8], vec![2u8, 3u8]],
        },
        Outer {
            id: 8u64,
            kind: Kind::Num(42u64),
            items: Vec::new(),
            blobs: Vec::new(),
        },
        Outer {
            id: 9u64,
            kind: Kind::Inner {
                name: String::from("hi"),
                tags: vec![String::from("a"), String::from("bb")],
            },
            items: vec![3u64],
            blobs: vec![vec![9u8]],
        },
        Outer {
            id: 10u64,
            kind: Kind::Inner {
                name: String::from("empty"),
                tags: Vec::new(),
            },
            items: Vec::new(),
            blobs: Vec::new(),
        },
    ];
    for outer in &samples {
        assert_roundtrip_(outer, &schema);
    }
    println!("mixed TagWidth + nested enum/struct + 字段级 Vec 往返通过");

    // 3. wire 形状：Outer 用 u16 key，Kind variant 与 Inner 字段用 u32 key。
    let outer = Outer {
        id: 7u64,
        kind: Kind::Unit,
        items: Vec::new(),
        blobs: Vec::new(),
    };
    let mut expected = vec![0x84u8];
    expected.extend(tag_bytes_vec_(schema.outer_tags[0], TagWidth::U16));
    expected.push(0x07u8);
    expected.extend(tag_bytes_vec_(schema.outer_tags[1], TagWidth::U16));
    expected.extend_from_slice(&[0x92u8]);
    expected.extend(tag_bytes_vec_(schema.kind_tags[0], TagWidth::U32));
    expected.push(0xc0u8);
    expected.extend(tag_bytes_vec_(schema.outer_tags[2], TagWidth::U16));
    expected.push(0x90u8);
    expected.extend(tag_bytes_vec_(schema.outer_tags[3], TagWidth::U16));
    expected.push(0x90u8);
    assert_eq!(encode_sync_bytes_(&outer, &schema), expected);

    let inner = Outer {
        id: 9u64,
        kind: Kind::Inner {
            name: String::from("hi"),
            tags: vec![String::from("a")],
        },
        items: Vec::new(),
        blobs: Vec::new(),
    };
    let bytes = encode_sync_bytes_(&inner, &schema);
    assert_eq!(bytes[0], 0x84u8);
    // Outer 的字段 key 是 0xcd；Kind 的 variant tag 与 Inner 字段 key 是 0xce。
    assert!(bytes.contains(&0xceu8));
    let first_ce = bytes
        .iter()
        .position(|byte| *byte == 0xceu8)
        .expect("kind tag");
    assert_eq!(bytes[first_ce - 1], 0x92u8); // enum outer array 后紧跟 u32 tag
    println!("wire 形状：outer u16 / kind u32 / inner u32 通过");

    // 4. mixed width 解码必须拒绝错误宽度。
    let wrong_outer = Schema::new_(TagWidth::U32, TagWidth::U32);
    let err = decode_sync_bytes_(&expected, wrong_outer).expect_err("outer 宽度不匹配");
    assert_eq!(err.kind, ErrorKind::Mp(MpDecodeKind::InvalidTag));

    let wrong_kind = Schema::new_(TagWidth::U16, TagWidth::U16);
    let err = decode_sync_bytes_(&expected, wrong_kind).expect_err("kind 宽度不匹配");
    assert_eq!(err.kind, ErrorKind::Mp(MpDecodeKind::InvalidTag));

    // 5. 字段级 Vec 的空/非空边界已覆盖；再验证空 items/blobs 的独用例。
    let empty_seqs = Outer {
        id: 11u64,
        kind: Kind::Num(0u64),
        items: Vec::new(),
        blobs: Vec::new(),
    };
    assert_roundtrip_(&empty_seqs, &schema);

    println!("nested probe ok");
}
