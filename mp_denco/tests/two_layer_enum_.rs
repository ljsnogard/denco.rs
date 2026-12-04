//! enum 双层状态机：MP `[variant_tag, payload]` + 序列事件 + Field Tag。
//!
//! 覆盖：unit / newtype / tuple / struct variant、Vec<u64|str|[u8]>、
//! variant tag 的 FNV 碰撞 rehash、struct variant 字段 tag、1 字节 sync/async。
//!
//! 这些类型是测试本地实现；正式的用户类型层 trait / 原语尚未提升为公共 API。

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

/// f999 / f1194 的 FNV-1a32 低 16 位相同，用来验证 variant tag 碰撞。
#[allow(non_camel_case_types)]
#[derive(Clone, Debug, PartialEq, Eq)]
enum Message {
    Unit,
    f999,
    f1194,
    Num(u64),
    Text(String<Global>),
    Pair(u64, String<Global>),
    Record { id: u64, name: String<Global> },
    Nums(Vec<u64>),
    Names(Vec<String<Global>>),
    Blobs(Vec<Vec<u8>>),
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 语义原语
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    U64,
    String,
    Bytes,
    Unit, // enum unit payload：wire 是 nil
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
    Tuple(Vec<Value>),
    Struct(Vec<(u32, Value)>),
    VecU64(Vec<u64>),
    VecStr(Vec<String<Global>>),
    VecBytes(Vec<Vec<u8>>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenEvent {
    SeqBegin { count: usize },
    SeqEnd,
    StructBegin { count: usize },
    StructEnd,
    VariantTag(u32),
    FieldKey(FieldKey),
    Value { kind: TokenKind, value: Value },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeAction {
    NeedSeqBegin,
    NeedSeqEnd,
    NeedStructBegin,
    NeedStructEnd,
    NeedVariantTag,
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum ValueRef<'v> {
    U64(u64),
    String(&'v str),
    Bytes(&'v [u8]),
    Null,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EncodeAction<'v> {
    WriteSeqBegin {
        count: usize,
    },
    WriteSeqEnd,
    WriteVariantTag {
        tag: u32,
    },
    WriteStructBegin {
        count: usize,
    },
    WriteStructEnd,
    WriteField {
        field: FieldRef,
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
    SeqBegin,
    SeqEnd,
    VariantTag,
    StructBegin,
    StructEnd,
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
    const fn bytes_(self) -> usize {
        match self {
            TagWidth::U16 => 2usize,
            TagWidth::U32 => 4usize,
        }
    }

    const fn mask_(self) -> u32 {
        match self {
            TagWidth::U16 => 0xffffu32,
            TagWidth::U32 => 0xffff_ffffu32,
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

fn fnv_with_salt_(name: &str, salt: u32) -> u32 {
    let mut bytes = Vec::with_capacity(name.len() + 5usize);
    bytes.extend_from_slice(name.as_bytes());
    bytes.push(0x1fu8);
    bytes.extend_from_slice(&salt.to_be_bytes());
    fnv1a32_(&bytes)
}

/// 显式 tag 优先；计算 tag 冲突时按 `name || 0x1F || salt_be32` rehash。
fn resolve_tags_(
    width: TagWidth,
    names: &[&str],
    explicit: &[Option<u32>],
) -> Result<Vec<u32>, std::string::String> {
    assert_eq!(names.len(), explicit.len());
    let mask = width.mask_();
    let mut tags: Vec<Option<u32>> = vec![None; names.len()];

    for (index, value) in explicit.iter().enumerate() {
        let Some(tag) = *value else {
            continue;
        };
        if tag & !mask != 0 {
            return Err(format!("显式 tag {tag} 超出值域"));
        }
        if tags.iter().flatten().any(|assigned| *assigned == tag) {
            return Err(format!("显式 tag {tag} 重复"));
        }
        tags[index] = Some(tag);
    }

    for index in 0..names.len() {
        if tags[index].is_some() {
            continue;
        }
        let name = names[index];
        let mut salt = 0u32;
        loop {
            let candidate = if salt == 0u32 {
                fnv1a32_(name.as_bytes()) & mask
            } else {
                fnv_with_salt_(name, salt) & mask
            };
            if tags.iter().flatten().all(|assigned| *assigned != candidate) {
                tags[index] = Some(candidate);
                break;
            }
            if salt == mask {
                return Err(format!("{width:?} tag 值域耗尽"));
            }
            salt += 1u32;
        }
    }

    Ok(tags
        .into_iter()
        .map(|tag| tag.expect("所有 tag 已分配"))
        .collect())
}

const VARIANT_NAMES: [&str; 10] = [
    "Unit", "f999", "f1194", "Num", "Text", "Pair", "Record", "Nums", "Names", "Blobs",
];
const RECORD_FIELDS: [&str; 2] = ["id", "name"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PayloadKind {
    Unit,
    Leaf(TokenKind),
    Tuple(&'static [TokenKind]),
    Struct(&'static [&'static str]),
    Seq(TokenKind),
}

const PAIR_KINDS: [TokenKind; 2] = [TokenKind::U64, TokenKind::String];

const PAYLOADS: [PayloadKind; 10] = [
    PayloadKind::Unit,
    PayloadKind::Unit,
    PayloadKind::Unit,
    PayloadKind::Leaf(TokenKind::U64),
    PayloadKind::Leaf(TokenKind::String),
    PayloadKind::Tuple(&PAIR_KINDS),
    PayloadKind::Struct(&RECORD_FIELDS),
    PayloadKind::Seq(TokenKind::U64),
    PayloadKind::Seq(TokenKind::String),
    PayloadKind::Seq(TokenKind::Bytes),
];

#[derive(Clone, Debug)]
struct FieldSchema {
    name: &'static str,
    tag: u32,
    kind: TokenKind,
}

#[derive(Clone, Debug)]
struct VariantSchema {
    name: &'static str,
    tag: u32,
    payload: PayloadKind,
    fields: Vec<FieldSchema>,
}

#[derive(Clone, Debug)]
struct Schema {
    tag_width: TagWidth,
    variants: Vec<VariantSchema>,
}

impl Schema {
    fn new_(tag_width: TagWidth) -> Self {
        let explicit = [None; 10];
        let tags = resolve_tags_(tag_width, &VARIANT_NAMES, &explicit).expect("variant tag");
        let field_tags =
            resolve_tags_(tag_width, &RECORD_FIELDS, &[None, None]).expect("field tag");
        let mut variants = Vec::with_capacity(VARIANT_NAMES.len());
        for index in 0..VARIANT_NAMES.len() {
            let payload = PAYLOADS[index];
            let fields = match payload {
                PayloadKind::Struct(names) => names
                    .iter()
                    .enumerate()
                    .map(|(field_index, name)| FieldSchema {
                        name,
                        tag: field_tags[field_index],
                        kind: match field_index {
                            0usize => TokenKind::U64,
                            _ => TokenKind::String,
                        },
                    })
                    .collect(),
                _ => Vec::new(),
            };
            variants.push(VariantSchema {
                name: VARIANT_NAMES[index],
                tag: tags[index],
                payload,
                fields,
            });
        }
        Schema {
            tag_width,
            variants,
        }
    }

    fn variant_by_tag_(&self, tag: u32) -> Option<usize> {
        self.variants.iter().position(|variant| variant.tag == tag)
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：解析 enum 的 parser
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnumStage {
    Tag,
    Payload,
    End,
}

enum Frame {
    Enum {
        stage: EnumStage,
        variant: Option<usize>,
        payload: Option<Value>,
    },
    Tuple {
        kinds: &'static [TokenKind],
        index: usize,
        values: Vec<Value>,
    },
    Struct {
        fields: Vec<FieldSchema>,
        seen: Vec<bool>,
        pending: Option<usize>,
        values: Vec<(u32, Value)>,
    },
    Seq {
        elem: TokenKind,
        count: usize,
        index: usize,
        values: Vec<Value>,
    },
}

struct Parser {
    schema: Schema,
    stack: Vec<Frame>,
    result: Option<Message>,
}

impl Parser {
    fn new_(schema: Schema) -> Self {
        Parser {
            schema,
            stack: Vec::new(),
            result: None,
        }
    }

    fn start_(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn next_action_(&self) -> DecodeAction {
        let Some(frame) = self.stack.last() else {
            return if self.result.is_some() {
                DecodeAction::Done
            } else {
                DecodeAction::NeedSeqBegin
            };
        };
        match frame {
            Frame::Enum {
                stage,
                variant,
                payload: _,
            } => match stage {
                EnumStage::Tag => DecodeAction::NeedVariantTag,
                EnumStage::Payload => {
                    let index = variant.expect("variant 已确定");
                    match self.schema.variants[index].payload {
                        PayloadKind::Unit => DecodeAction::NeedValue {
                            kind: TokenKind::Unit,
                        },
                        PayloadKind::Leaf(kind) => DecodeAction::NeedValue { kind },
                        PayloadKind::Tuple(_) | PayloadKind::Seq(_) => DecodeAction::NeedSeqBegin,
                        PayloadKind::Struct(_) => DecodeAction::NeedStructBegin,
                    }
                }
                EnumStage::End => DecodeAction::NeedSeqEnd,
            },
            Frame::Tuple {
                kinds,
                index,
                values: _,
            } => {
                if *index < kinds.len() {
                    DecodeAction::NeedValue {
                        kind: kinds[*index],
                    }
                } else {
                    DecodeAction::NeedSeqEnd
                }
            }
            Frame::Struct {
                fields,
                seen,
                pending,
                values: _,
            } => {
                if let Some(field) = *pending {
                    DecodeAction::NeedValue {
                        kind: fields[field].kind,
                    }
                } else if seen.iter().all(|seen| *seen) {
                    DecodeAction::NeedStructEnd
                } else {
                    DecodeAction::NeedField
                }
            }
            Frame::Seq {
                elem,
                count,
                index,
                values: _,
            } => {
                if index < count {
                    DecodeAction::NeedValue { kind: *elem }
                } else {
                    DecodeAction::NeedSeqEnd
                }
            }
        }
    }

    fn deliver_(&mut self, value: Value) -> Result<(), MessageError> {
        let Some(frame) = self.stack.last_mut() else {
            return Err(MessageError::UnexpectedToken);
        };
        let Frame::Enum {
            stage,
            payload,
            variant: _,
        } = frame
        else {
            return Err(MessageError::UnexpectedToken);
        };
        *payload = Some(value);
        *stage = EnumStage::End;
        Ok(())
    }

    fn finish_message_(
        &mut self,
        variant: usize,
        payload: Option<Value>,
    ) -> Result<Message, MessageError> {
        let payload = payload.ok_or(MessageError::MissingField)?;
        let message = match (variant, payload) {
            (0usize, Value::Null) => Message::Unit,
            (1usize, Value::Null) => Message::f999,
            (2usize, Value::Null) => Message::f1194,
            (3usize, Value::U64(value)) => Message::Num(value),
            (4usize, Value::String(value)) => Message::Text(value),
            (5usize, Value::Tuple(values)) => {
                let mut iter = values.into_iter();
                let Some(Value::U64(id)) = iter.next() else {
                    return Err(MessageError::WrongType);
                };
                let Some(Value::String(name)) = iter.next() else {
                    return Err(MessageError::WrongType);
                };
                if iter.next().is_some() {
                    return Err(MessageError::WrongType);
                }
                Message::Pair(id, name)
            }
            (6usize, Value::Struct(values)) => {
                let schema = &self.schema.variants[6usize];
                let mut id = None;
                let mut name = None;
                for (tag, value) in values {
                    let Some(field) = schema.fields.iter().position(|field| field.tag == tag)
                    else {
                        return Err(MessageError::UnknownField);
                    };
                    match (field, value) {
                        (0usize, Value::U64(value)) => id = Some(value),
                        (1usize, Value::String(value)) => name = Some(value),
                        _ => return Err(MessageError::WrongType),
                    }
                }
                Message::Record {
                    id: id.ok_or(MessageError::MissingField)?,
                    name: name.ok_or(MessageError::MissingField)?,
                }
            }
            (7usize, Value::VecU64(values)) => Message::Nums(values),
            (8usize, Value::VecStr(values)) => Message::Names(values),
            (9usize, Value::VecBytes(values)) => Message::Blobs(values),
            _ => return Err(MessageError::WrongType),
        };
        Ok(message)
    }

    fn on_event_(&mut self, event: TokenEvent) -> Result<DecodeAction, MessageError> {
        match event {
            TokenEvent::SeqBegin { count } => {
                if self.stack.is_empty() {
                    if count != 2usize {
                        return Err(MessageError::CountMismatch);
                    }
                    self.stack.push(Frame::Enum {
                        stage: EnumStage::Tag,
                        variant: None,
                        payload: None,
                    });
                } else {
                    let parent = self.stack.last_mut().expect("parent 存在");
                    let Frame::Enum {
                        stage,
                        variant,
                        payload: _,
                    } = parent
                    else {
                        return Err(MessageError::UnexpectedToken);
                    };
                    if *stage != EnumStage::Payload {
                        return Err(MessageError::UnexpectedToken);
                    }
                    let index = variant.ok_or(MessageError::UnexpectedToken)?;
                    match self.schema.variants[index].payload {
                        PayloadKind::Tuple(kinds) => {
                            self.stack.push(Frame::Tuple {
                                kinds,
                                index: 0usize,
                                values: Vec::new(),
                            });
                        }
                        PayloadKind::Seq(elem) => {
                            self.stack.push(Frame::Seq {
                                elem,
                                count,
                                index: 0usize,
                                values: Vec::new(),
                            });
                        }
                        _ => return Err(MessageError::UnexpectedToken),
                    }
                }
            }
            TokenEvent::SeqEnd => {
                let frame = self.stack.pop().ok_or(MessageError::UnexpectedToken)?;
                match frame {
                    Frame::Enum {
                        stage,
                        variant,
                        payload,
                    } => {
                        if stage != EnumStage::End {
                            return Err(MessageError::UnexpectedToken);
                        }
                        let message = self
                            .finish_message_(variant.ok_or(MessageError::MissingField)?, payload)?;
                        self.result = Some(message);
                    }
                    Frame::Tuple { values, .. } => {
                        self.deliver_(Value::Tuple(values))?;
                    }
                    Frame::Seq { elem, values, .. } => {
                        let value = match elem {
                            TokenKind::U64 => {
                                let mut out = Vec::with_capacity(values.len());
                                for value in values {
                                    let Value::U64(value) = value else {
                                        return Err(MessageError::WrongType);
                                    };
                                    out.push(value);
                                }
                                Value::VecU64(out)
                            }
                            TokenKind::String => {
                                let mut out = Vec::with_capacity(values.len());
                                for value in values {
                                    let Value::String(value) = value else {
                                        return Err(MessageError::WrongType);
                                    };
                                    out.push(value);
                                }
                                Value::VecStr(out)
                            }
                            TokenKind::Bytes => {
                                let mut out = Vec::with_capacity(values.len());
                                for value in values {
                                    let Value::Bytes(value) = value else {
                                        return Err(MessageError::WrongType);
                                    };
                                    out.push(value);
                                }
                                Value::VecBytes(out)
                            }
                            TokenKind::Unit => return Err(MessageError::WrongType),
                        };
                        self.deliver_(value)?;
                    }
                    Frame::Struct { .. } => return Err(MessageError::UnexpectedToken),
                }
            }
            TokenEvent::StructBegin { count } => {
                let parent = self.stack.last_mut().ok_or(MessageError::UnexpectedToken)?;
                let Frame::Enum {
                    stage,
                    variant,
                    payload: _,
                } = parent
                else {
                    return Err(MessageError::UnexpectedToken);
                };
                if *stage != EnumStage::Payload {
                    return Err(MessageError::UnexpectedToken);
                }
                let index = variant.ok_or(MessageError::UnexpectedToken)?;
                let PayloadKind::Struct(_) = self.schema.variants[index].payload else {
                    return Err(MessageError::UnexpectedToken);
                };
                if count != self.schema.variants[index].fields.len() {
                    return Err(MessageError::CountMismatch);
                }
                let fields = self.schema.variants[index].fields.clone();
                let seen = vec![false; fields.len()];
                self.stack.push(Frame::Struct {
                    fields,
                    seen,
                    pending: None,
                    values: Vec::new(),
                });
            }
            TokenEvent::StructEnd => {
                let frame = self.stack.pop().ok_or(MessageError::UnexpectedToken)?;
                let Frame::Struct {
                    fields,
                    seen,
                    values,
                    ..
                } = frame
                else {
                    return Err(MessageError::UnexpectedToken);
                };
                if !seen.iter().all(|seen| *seen) || fields.len() != values.len() {
                    return Err(MessageError::MissingField);
                }
                self.deliver_(Value::Struct(values))?;
            }
            TokenEvent::VariantTag(tag) => {
                let frame = self.stack.last_mut().ok_or(MessageError::UnexpectedToken)?;
                let Frame::Enum {
                    stage,
                    variant,
                    payload: _,
                } = frame
                else {
                    return Err(MessageError::UnexpectedToken);
                };
                if *stage != EnumStage::Tag {
                    return Err(MessageError::UnexpectedToken);
                }
                let index = self
                    .schema
                    .variant_by_tag_(tag)
                    .ok_or(MessageError::UnknownVariant)?;
                *variant = Some(index);
                *stage = EnumStage::Payload;
            }
            TokenEvent::FieldKey(FieldKey::Tag(tag)) => {
                let frame = self.stack.last_mut().ok_or(MessageError::UnexpectedToken)?;
                let Frame::Struct {
                    fields,
                    seen,
                    pending,
                    values: _,
                } = frame
                else {
                    return Err(MessageError::UnexpectedToken);
                };
                if pending.is_some() {
                    return Err(MessageError::UnexpectedToken);
                }
                let Some(index) = fields.iter().position(|field| field.tag == tag) else {
                    return Err(MessageError::UnknownField);
                };
                if seen[index] {
                    return Err(MessageError::DuplicateField);
                }
                seen[index] = true;
                *pending = Some(index);
            }
            TokenEvent::Value { kind, value } => {
                let frame = self.stack.last_mut().ok_or(MessageError::UnexpectedToken)?;
                match frame {
                    Frame::Enum { stage, payload, .. } => {
                        if *stage != EnumStage::Payload {
                            return Err(MessageError::UnexpectedToken);
                        }
                        *payload = Some(value);
                        *stage = EnumStage::End;
                    }
                    Frame::Tuple {
                        kinds,
                        index,
                        values,
                    } => {
                        if *index >= kinds.len() || kinds[*index] != kind {
                            return Err(MessageError::WrongType);
                        }
                        values.push(value);
                        *index += 1usize;
                    }
                    Frame::Struct {
                        fields,
                        pending,
                        values,
                        ..
                    } => {
                        let Some(field) = pending.take() else {
                            return Err(MessageError::UnexpectedToken);
                        };
                        if fields[field].kind != kind {
                            return Err(MessageError::WrongType);
                        }
                        values.push((fields[field].tag, value));
                    }
                    Frame::Seq {
                        elem,
                        index,
                        values,
                        ..
                    } => {
                        if *elem != kind {
                            return Err(MessageError::WrongType);
                        }
                        values.push(value);
                        *index += 1usize;
                    }
                }
            }
        }
        Ok(self.next_action_())
    }

    fn finish_(self) -> Result<Message, Self> {
        match self.result {
            Some(message) if self.stack.is_empty() => Ok(message),
            _ => Err(self),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：生成动作计划
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct PlanGenerator<'v> {
    plan: Vec<EncodeAction<'v>>,
    index: usize,
}

impl<'v> PlanGenerator<'v> {
    fn new_(message: &'v Message, schema: &Schema) -> Self {
        let mut plan = Vec::new();
        build_plan_(message, schema, &mut plan);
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

fn build_plan_<'v>(message: &'v Message, schema: &Schema, plan: &mut Vec<EncodeAction<'v>>) {
    let variant = match message {
        Message::Unit => 0usize,
        Message::f999 => 1usize,
        Message::f1194 => 2usize,
        Message::Num(_) => 3usize,
        Message::Text(_) => 4usize,
        Message::Pair(_, _) => 5usize,
        Message::Record { .. } => 6usize,
        Message::Nums(_) => 7usize,
        Message::Names(_) => 8usize,
        Message::Blobs(_) => 9usize,
    };
    let variant_schema = &schema.variants[variant];
    plan.push(EncodeAction::WriteSeqBegin { count: 2usize });
    plan.push(EncodeAction::WriteVariantTag {
        tag: variant_schema.tag,
    });
    match message {
        Message::Unit | Message::f999 | Message::f1194 => {
            plan.push(EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            });
        }
        Message::Num(value) => {
            plan.push(EncodeAction::WriteValue {
                kind: TokenKind::U64,
                value: ValueRef::U64(*value),
            });
        }
        Message::Text(value) => {
            plan.push(EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: ValueRef::String(value),
            });
        }
        Message::Pair(id, name) => {
            plan.push(EncodeAction::WriteSeqBegin { count: 2usize });
            plan.push(EncodeAction::WriteValue {
                kind: TokenKind::U64,
                value: ValueRef::U64(*id),
            });
            plan.push(EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: ValueRef::String(name),
            });
            plan.push(EncodeAction::WriteSeqEnd);
        }
        Message::Record { id, name } => {
            let fields = &variant_schema.fields;
            plan.push(EncodeAction::WriteStructBegin { count: 2usize });
            plan.push(EncodeAction::WriteField {
                field: field_ref_(0usize, fields[0usize].name, fields[0usize].tag),
                kind: TokenKind::U64,
                value: ValueRef::U64(*id),
            });
            plan.push(EncodeAction::WriteField {
                field: field_ref_(1usize, fields[1usize].name, fields[1usize].tag),
                kind: TokenKind::String,
                value: ValueRef::String(name),
            });
            plan.push(EncodeAction::WriteStructEnd);
        }
        Message::Nums(values) => {
            plan.push(EncodeAction::WriteSeqBegin {
                count: values.len(),
            });
            for value in values {
                plan.push(EncodeAction::WriteValue {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(*value),
                });
            }
            plan.push(EncodeAction::WriteSeqEnd);
        }
        Message::Names(values) => {
            plan.push(EncodeAction::WriteSeqBegin {
                count: values.len(),
            });
            for value in values {
                plan.push(EncodeAction::WriteValue {
                    kind: TokenKind::String,
                    value: ValueRef::String(value),
                });
            }
            plan.push(EncodeAction::WriteSeqEnd);
        }
        Message::Blobs(values) => {
            plan.push(EncodeAction::WriteSeqBegin {
                count: values.len(),
            });
            for value in values {
                plan.push(EncodeAction::WriteValue {
                    kind: TokenKind::Bytes,
                    value: ValueRef::Bytes(value.as_slice()),
                });
            }
            plan.push(EncodeAction::WriteSeqEnd);
        }
    }
    plan.push(EncodeAction::WriteSeqEnd);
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
            "enum 产品机错误（{:?}），本次读取 {}，累计 {} 字节",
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
            "enum 编码产品机错误（{:?}），本次写入 {}，累计 {} 字节",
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
// 解码 token 层：容器头、固定宽度 tag、nil、叶子 codec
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
    Seq { count: usize, entries: usize },
    Struct { count: usize, entries: usize },
}

struct DecodeState {
    stack: Vec<ContainerFrame>,
    active_tag: Option<TagDec>,
    tag_is_field: bool,
    active_value: Option<LeafDecoder>,
    total: usize,
}

struct EnumDecoder<'a> {
    parser: &'a mut Parser,
    state: &'a mut DecodeState,
    tag_width: TagWidth,
    action: DecodeAction,
}

impl EnumDecoder<'_> {
    fn progress_(&mut self, read: usize, needed: usize) -> DecodeMachineStatus {
        self.state.total += read;
        DecodeMachineStatus::Progress { read, needed }
    }

    fn current_is_seq_(&self) -> bool {
        matches!(self.state.stack.last(), Some(ContainerFrame::Seq { .. }))
    }

    fn consume_element_(&mut self) {
        if let Some(frame) = self.state.stack.last_mut() {
            match frame {
                ContainerFrame::Seq { entries, .. } => *entries += 1usize,
                ContainerFrame::Struct { .. } => {}
            }
        }
    }

    fn consume_key_(&mut self, is_field: bool) {
        if let Some(frame) = self.state.stack.last_mut() {
            match frame {
                ContainerFrame::Seq { entries, .. } if !is_field => *entries += 1usize,
                ContainerFrame::Struct { entries, .. } if is_field => *entries += 1usize,
                _ => {}
            }
        }
    }

    fn next_action_(&mut self, event: TokenEvent, read: usize) -> Result<(), ProbeError> {
        self.action = self.parser.on_event_(event).map_err(|err| {
            ProbeError::new_(ErrorKind::Message(err), read, self.state.total + read)
        })?;
        Ok(())
    }
}

impl TrDecodeMachine for EnumDecoder<'_> {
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
                        self.consume_key_(is_field);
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
                            let parent_is_seq = self.current_is_seq_();
                            if parent_is_seq {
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
                DecodeAction::NeedStructBegin => {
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
                            if self.current_is_seq_() {
                                self.consume_element_();
                            }
                            self.state.stack.push(ContainerFrame::Struct {
                                count,
                                entries: 0usize,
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
                DecodeAction::NeedVariantTag => {
                    if self.state.active_tag.is_none() {
                        self.state.tag_is_field = false;
                        self.state.active_tag = Some(TagDec::new_(self.tag_width));
                    }
                }
                DecodeAction::NeedField => {
                    if self.state.active_tag.is_none() {
                        self.state.tag_is_field = true;
                        self.state.active_tag = Some(TagDec::new_(self.tag_width));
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
                DecodeAction::NeedStructEnd => {
                    let frame = self.state.stack.pop().ok_or_else(|| {
                        ProbeError::new_(
                            ErrorKind::Message(MessageError::UnexpectedToken),
                            read,
                            self.state.total + read,
                        )
                    })?;
                    let ContainerFrame::Struct { count, entries } = frame else {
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码 token 层：容器头、固定宽度 tag、nil、叶子 codec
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
        kind: TokenKind,
        value: ValueRef<'v>,
        tag_width: TagWidth,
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
                kind,
                value,
                tag_width,
                tag,
                leaf,
            } => {
                let mut written = 0usize;
                if tag.is_none() {
                    let (bytes, len) = tag_bytes_(field.tag, *tag_width);
                    *tag = Some(BytesWriter::new_(bytes, len));
                }
                let tag_status = tag.as_mut().expect("tag 存在").feed_(&mut tx[written..]);
                match tag_status {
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
                    *leaf = Some(LeafEncoder::new_(*kind, value.clone()));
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

struct EnumEncoderMachine<'a, 'v> {
    generator: &'a mut PlanGenerator<'v>,
    state: &'a mut EncodeState<'v>,
    tag_width: TagWidth,
}

fn make_writer_<'v>(
    action: EncodeAction<'v>,
    tag_width: TagWidth,
) -> (ActionWriter<'v>, EncodeAck) {
    match action {
        EncodeAction::WriteSeqBegin { count } => {
            let (bytes, len) = array_header_(count);
            (
                ActionWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::SeqBegin,
            )
        }
        EncodeAction::WriteSeqEnd => (ActionWriter::Noop, EncodeAck::SeqEnd),
        EncodeAction::WriteVariantTag { tag } => {
            let (bytes, len) = tag_bytes_(tag, tag_width);
            (
                ActionWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::VariantTag,
            )
        }
        EncodeAction::WriteStructBegin { count } => {
            let (bytes, len) = map_header_(count);
            (
                ActionWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::StructBegin,
            )
        }
        EncodeAction::WriteStructEnd => (ActionWriter::Noop, EncodeAck::StructEnd),
        EncodeAction::WriteField { field, kind, value } => (
            ActionWriter::Field {
                field,
                kind,
                value,
                tag_width,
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

impl<'v> TrEncodeMachine for EnumEncoderMachine<'_, 'v> {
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
                    let (writer, ack) = make_writer_(action, self.tag_width);
                    self.state.active = Some((writer, ack));
                }
            }
        }
    }
}

struct EnumEncoder<'v> {
    generator: PlanGenerator<'v>,
    state: EncodeState<'v>,
    tag_width: TagWidth,
}

impl<'v> EnumEncoder<'v> {
    fn new_(message: &'v Message, schema: &Schema) -> Self {
        EnumEncoder {
            generator: PlanGenerator::new_(message, schema),
            state: EncodeState {
                active: None,
                total: 0usize,
            },
            tag_width: schema.tag_width,
        }
    }
}

impl<'v> TrEncoder<Message> for EnumEncoder<'v> {
    type Error = EncodeProbeError;
    type Machine<'a>
        = EnumEncoderMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        EnumEncoderMachine {
            generator: &mut self.generator,
            state: &mut self.state,
            tag_width: self.tag_width,
        }
    }
}

struct EnumDecoderWrap {
    parser: Parser,
    state: DecodeState,
    tag_width: TagWidth,
}

impl EnumDecoderWrap {
    fn new_(schema: Schema) -> Self {
        let tag_width = schema.tag_width;
        let parser = Parser::new_(schema);
        assert_eq!(parser.start_(), DecodeAction::NeedSeqBegin);
        EnumDecoderWrap {
            parser,
            state: DecodeState {
                stack: Vec::new(),
                active_tag: None,
                tag_is_field: false,
                active_value: None,
                total: 0usize,
            },
            tag_width,
        }
    }
}

impl TrDecoder<Message> for EnumDecoderWrap {
    type Error = ProbeError;
    type Machine<'a> = EnumDecoder<'a>;
    type Output = Message;

    fn machine(&mut self) -> Self::Machine<'_> {
        let action = self.parser.start_();
        EnumDecoder {
            parser: &mut self.parser,
            state: &mut self.state,
            tag_width: self.tag_width,
            action,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        let EnumDecoderWrap {
            parser,
            state,
            tag_width,
        } = self;
        match parser.finish_() {
            Ok(message) => Ok(message),
            Err(parser) => Err(EnumDecoderWrap {
                parser,
                state,
                tag_width,
            }),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 同步 / 异步驱动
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

fn decode_sync_bytes_(bytes: &[u8], schema: Schema) -> Result<Message, ProbeError> {
    let mut reader = std::io::BufReader::with_capacity(1usize, bytes);
    match decode_sync_impl_(EnumDecoderWrap::new_(schema), &mut reader) {
        Ok(message) => Ok(message),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("同步解码出现设备/契约错误：{other:?}"),
    }
}

fn decode_async_bytes_(bytes: &[u8], schema: Schema) -> Result<Message, ProbeError> {
    let mut reader = SliceBuffRead::new(bytes);
    match block_on_(decode_async_impl_(
        EnumDecoderWrap::new_(schema),
        &mut reader,
        NonCancellableToken::new(),
    )) {
        Ok(message) => Ok(message),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("异步解码出现设备/契约错误：{other:?}"),
    }
}

fn encode_sync_bytes_(message: &Message, schema: &Schema) -> Vec<u8> {
    let mut encoder = EnumEncoder::new_(message, schema);
    let mut out = Vec::new();
    encode_sync_impl_(&mut encoder, &mut out).unwrap_or_else(|err| panic!("同步编码失败：{err}"));
    out
}

fn encode_async_bytes_(message: &Message, schema: &Schema) -> Vec<u8> {
    let mut encoder = EnumEncoder::new_(message, schema);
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

fn assert_roundtrip_(message: &Message, schema: &Schema) {
    let sync_bytes = encode_sync_bytes_(message, schema);
    let async_bytes = encode_async_bytes_(message, schema);
    assert_eq!(sync_bytes, async_bytes, "同步/异步编码字节不同");
    let sync_out = decode_sync_bytes_(&sync_bytes, schema.clone()).expect("同步解码");
    let async_out = decode_async_bytes_(&sync_bytes, schema.clone()).expect("异步解码");
    assert_eq!(sync_out, *message, "同步解码结果不符");
    assert_eq!(async_out, *message, "异步解码结果不符");
}

fn unit_bytes_(schema: &Schema, variant: usize) -> Vec<u8> {
    let mut bytes = vec![0x92u8];
    bytes.extend(tag_bytes_vec_(
        schema.variants[variant].tag,
        schema.tag_width,
    ));
    bytes.push(0xc0u8);
    bytes
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 enum variant tag 的 FNV 碰撞与 rehash。
/// Verify FNV collision and rehash for enum variant tags.
///
/// - 测试目标 / Goal：u16 下 `f999` / `f1194` 的原始 FNV 低 16 位相同，rehash
///   后必须不同；u32 下完整 FNV 不同，不触发 rehash。
///   / Under u16 the raw low 16 bits of `f999` / `f1194` collide and must be
///   rehashed; under u32 they differ and must not be rehashed.
/// - 测试手段 / Method：用 `Schema::new_` 解析两种宽度，比较 tag 与原始 FNV。
///   / Build schemas for both widths and compare tags with raw FNV.
/// - 判定标准 / Criteria：u16 两 tag 不同且 f1194 不等于原始值；u32 等于原始值。
///   / u16 tags differ and f1194 is rehashed; u32 tags equal raw FNV.
#[test]
fn variant_tag_collision_rehash_() {
    let schema16 = Schema::new_(TagWidth::U16);
    let schema32 = Schema::new_(TagWidth::U32);
    let raw_f999 = fnv1a32_("f999".as_bytes());
    let raw_f1194 = fnv1a32_("f1194".as_bytes());
    assert_eq!(raw_f999 & 0xffff, raw_f1194 & 0xffff);
    assert_ne!(schema16.variants[1].tag, schema16.variants[2].tag);
    assert_eq!(schema16.variants[1].tag, raw_f999 & 0xffff);
    assert_ne!(schema16.variants[2].tag, raw_f1194 & 0xffff);
    assert_eq!(schema32.variants[1].tag, raw_f999);
    assert_eq!(schema32.variants[2].tag, raw_f1194);
    assert_eq!(schema16.variants[7].name, "Nums");
}

/// 验证 10 个 enum variant 在 1 字节同步/异步下往返。
/// Verify all 10 enum variants round-trip under 1-byte sync/async drivers.
///
/// - 测试目标 / Goal：unit/newtype/tuple/struct variant 与 Vec<u64|str|[u8]>
///   都能通过 `[variant_tag, payload]` 编解码。
///   / Unit/newtype/tuple/struct variants and `Vec<u64|str|[u8]>` round-trip
///   through `[variant_tag, payload]`.
/// - 测试手段 / Method：每个样例分别在 u16/u32 schema 下编码同步/异步并解码。
///   / Encode/decode each sample with u16/u32 schemas on both drivers.
/// - 判定标准 / Criteria：同步/异步字节相等，解码结果等于原值。
///   / Sync/async bytes match and decoded values equal the originals.
#[test]
fn enum_variants_sync_async_1byte_() {
    let schema16 = Schema::new_(TagWidth::U16);
    let schema32 = Schema::new_(TagWidth::U32);
    let samples = [
        Message::Unit,
        Message::f999,
        Message::f1194,
        Message::Num(42u64),
        Message::Text(String::from("hi")),
        Message::Pair(7u64, String::from("hi")),
        Message::Record {
            id: 7u64,
            name: String::from("hi"),
        },
        Message::Nums(vec![1u64, 2u64, 3u64]),
        Message::Names(vec![String::from("a"), String::from("bb")]),
        Message::Blobs(vec![vec![1u8], vec![2u8, 3u8]]),
    ];
    for message in &samples {
        assert_roundtrip_(message, &schema16);
        assert_roundtrip_(message, &schema32);
    }
}

/// 验证关键 variant 的实际 MP 字节形状。
/// Verify the actual MP byte shape of key variants.
///
/// - 测试目标 / Goal：外层 fixarray(2)、variant tag 固定宽度、unit 用 nil、
///   struct variant 用嵌套 map + 字段 tag、Vec 用嵌套 array。
///   / Outer fixarray(2), fixed-width variant tag, nil unit payload, nested map
///   with field tags for struct variants, and nested arrays for `Vec`.
/// - 测试手段 / Method：手工构造 unit/pair/record/nums 的期望字节并比较。
///   / Build expected bytes for unit/pair/record/nums and compare.
/// - 判定标准 / Criteria：编码字节与手写期望完全一致。
///   / Encoded bytes exactly equal the hand-built expectations.
#[test]
fn enum_wire_shape_() {
    let schema = Schema::new_(TagWidth::U16);

    let unit = unit_bytes_(&schema, 0usize);
    assert_eq!(encode_sync_bytes_(&Message::Unit, &schema), unit);
    assert_eq!(unit[0], 0x92u8);
    assert_eq!(unit[1], 0xcdu8);
    assert_eq!(*unit.last().expect("unit 非空"), 0xc0u8);

    let mut pair = vec![0x92u8];
    pair.extend(tag_bytes_vec_(schema.variants[5].tag, schema.tag_width));
    pair.extend_from_slice(&[0x92u8, 0x07u8, 0xa2u8, b'h', b'i']);
    assert_eq!(
        encode_sync_bytes_(&Message::Pair(7u64, String::from("hi")), &schema),
        pair
    );

    let mut record = vec![0x92u8];
    record.extend(tag_bytes_vec_(schema.variants[6].tag, schema.tag_width));
    record.push(0x82u8);
    record.extend(tag_bytes_vec_(
        schema.variants[6].fields[0].tag,
        schema.tag_width,
    ));
    record.push(0x07u8);
    record.extend(tag_bytes_vec_(
        schema.variants[6].fields[1].tag,
        schema.tag_width,
    ));
    record.extend_from_slice(&[0xa2u8, b'h', b'i']);
    assert_eq!(
        encode_sync_bytes_(
            &Message::Record {
                id: 7u64,
                name: String::from("hi")
            },
            &schema
        ),
        record
    );

    let mut nums = vec![0x92u8];
    nums.extend(tag_bytes_vec_(schema.variants[7].tag, schema.tag_width));
    nums.extend_from_slice(&[0x93u8, 1u8, 2u8, 3u8]);
    assert_eq!(
        encode_sync_bytes_(&Message::Nums(vec![1u64, 2u64, 3u64]), &schema),
        nums
    );
}

/// 验证空 Vec 与单元素 Vec 的序列事件路径。
/// Verify the empty/single-element `Vec` sequence paths.
///
/// - 测试目标 / Goal：`SeqBegin(0)` 立即 `SeqEnd`，以及单元素 Vec 的边界。
///   / `SeqBegin(0)` immediately closes, and single-element vectors work.
/// - 测试手段 / Method：对 `Nums([])`、`Names(["only"])` 做 1 字节往返。
///   / Round-trip `Nums([])` and `Names(["only"])` at 1-byte windows.
/// - 判定标准 / Criteria：编码/解码往返等于原值。
///   / Encoding/decoding round-trip equals the original.
#[test]
fn enum_vec_edge_cases_() {
    let schema = Schema::new_(TagWidth::U16);
    assert_roundtrip_(&Message::Nums(Vec::new()), &schema);
    assert_roundtrip_(&Message::Names(vec![String::from("only")]), &schema);
}

/// 验证 enum 的错误路径。
/// Verify enum error paths.
///
/// - 测试目标 / Goal：未知 variant tag、u16/u32 宽度不匹配、外层 count 不是 2
///   都返回明确错误。
///   / Unknown variant tag, width mismatch, and outer count != 2 fail clearly.
/// - 测试手段 / Method：构造对应字节流并解码。
///   / Decode hand-built byte streams for each case.
/// - 判定标准 / Criteria：错误分别是 `UnknownVariant`、`InvalidTag`、
///   `CountMismatch`。
///   / Errors are `UnknownVariant`, `InvalidTag`, `CountMismatch`.
#[test]
fn enum_error_paths_() {
    let schema16 = Schema::new_(TagWidth::U16);
    let schema32 = Schema::new_(TagWidth::U32);

    let mut unknown = vec![0x92u8];
    unknown.extend_from_slice(&[0xcdu8, 0xffu8, 0xffu8, 0xc0u8]);
    let err = decode_sync_bytes_(&unknown, schema16.clone()).expect_err("未知 variant");
    assert_eq!(err.kind, ErrorKind::Message(MessageError::UnknownVariant));

    let mut wrong_width = vec![0x92u8];
    wrong_width.extend(tag_bytes_vec_(schema16.variants[0].tag, TagWidth::U16));
    wrong_width.push(0xc0u8);
    let err = decode_sync_bytes_(&wrong_width, schema32).expect_err("宽度不匹配");
    assert_eq!(err.kind, ErrorKind::Mp(MpDecodeKind::InvalidTag));

    let err = decode_sync_bytes_(&[0x93u8, 0xc0u8, 0xc0u8, 0xc0u8], schema16)
        .expect_err("outer count 不是 2");
    assert_eq!(err.kind, ErrorKind::Message(MessageError::CountMismatch));
}
