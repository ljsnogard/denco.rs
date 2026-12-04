//! 方案 A：每类型一个状态机 + 静态子机组合。
//!
//! 父机以 `Option<子机>` 持有嵌套类型的 parser/generator；进入嵌套字段/variant
//! 时调用子机的 `start()` / `next()`，子机返回 `Done` 时由父机拦截、取回
//! `Output`（解码）或切换自己的收尾动作（编码）。全程无 dyn、无堆分配。
//!
//! 关键点：`TAG_WIDTH` 与子机类型都来自类型系统
//! （`<InnerParser as TrMessageDecoder>::TAG_WIDTH`），父机不硬编码宽度。

use crate::primitives_::{
    DecodeAction, EncodeAck, EncodeAction, FieldKey, TagWidth, TokenEvent, TokenKind,
    TrMessageDecoder, TrMessageEncoder, TrMessageError, Value, ValueRef,
};
use crate::schema_::{
    INNER_FIELD_CODE, INNER_FIELD_COUNT, INNER_KIND_TAG_A, INNER_KIND_TAG_B, INNER_KIND_TAG_WIDTH,
    INNER_TAG_CODE, INNER_TAG_WIDTH, Inner, InnerKind, KIND_TAG_DEEP, KIND_TAG_NESTED,
    KIND_TAG_NUM, KIND_TAG_WIDTH, Kind, OUTER_FIELD_COUNT, OUTER_FIELD_ID, OUTER_FIELD_ITEMS,
    OUTER_FIELD_KIND, OUTER_FIELD_META, OUTER_TAG_ID, OUTER_TAG_ITEMS, OUTER_TAG_KIND,
    OUTER_TAG_META, OUTER_TAG_WIDTH, Outer, UNION_ARITY, inner_field_ref_, outer_field_ref_,
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// Inner：struct 子机
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerDecodeState {
    Start,
    Fields,
    CodeValue,
    Done,
}

/// `Inner` 的解码 parser。
pub(crate) struct InnerParser {
    state_: InnerDecodeState,
    seen_code_: bool,
    code_: Option<u64>,
    output_: Option<Inner>,
}

impl InnerParser {
    pub(crate) fn new_() -> Self {
        Self {
            state_: InnerDecodeState::Start,
            seen_code_: false,
            code_: None,
            output_: None,
        }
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
                if count != INNER_FIELD_COUNT {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = InnerDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (InnerDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Tag(INNER_TAG_CODE))) => {
                if self.seen_code_ {
                    return Err(TrMessageError::DuplicateField);
                }
                self.seen_code_ = true;
                self.state_ = InnerDecodeState::CodeValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (InnerDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Tag(_))) => {
                Err(TrMessageError::UnknownField)
            }
            (
                InnerDecodeState::CodeValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.code_ = Some(value);
                self.state_ = InnerDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (InnerDecodeState::CodeValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (InnerDecodeState::Fields, TokenEvent::StructEnd) => {
                let code = self.code_.ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Inner { code });
                self.state_ = InnerDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(mut self) -> Result<Inner, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerEncodeState {
    Start,
    Field,
    End,
    Done,
}

/// `Inner` 的编码 generator。
pub(crate) struct InnerGen<'v> {
    value_: &'v Inner,
    state_: InnerEncodeState,
}

impl<'v> InnerGen<'v> {
    pub(crate) fn new_(value: &'v Inner) -> Self {
        Self {
            value_: value,
            state_: InnerEncodeState::Start,
        }
    }
}

impl<'v> TrMessageEncoder for InnerGen<'v> {
    const TAG_WIDTH: TagWidth = INNER_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction {
        match self.state_ {
            InnerEncodeState::Start => EncodeAction::WriteStructBegin {
                count: INNER_FIELD_COUNT,
                key_width: Self::TAG_WIDTH,
            },
            InnerEncodeState::Field => EncodeAction::WriteField {
                field: inner_field_ref_(INNER_FIELD_CODE),
                key_width: Self::TAG_WIDTH,
                kind: TokenKind::U64,
                value: ValueRef::U64(self.value_.code),
            },
            InnerEncodeState::End => EncodeAction::WriteStructEnd,
            InnerEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        self.state_ = match (self.state_, ack) {
            (InnerEncodeState::Start, EncodeAck::StructBegin) => InnerEncodeState::Field,
            (InnerEncodeState::Field, EncodeAck::Field) => InnerEncodeState::End,
            (InnerEncodeState::End, EncodeAck::StructEnd) => InnerEncodeState::Done,
            (state, _) => state,
        };
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// InnerKind：enum 子机（unit / newtype）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerKindDecodeState {
    Start,
    Tag,
    AValue,
    BValue,
    UnionEnd,
    Done,
}

/// `InnerKind` 的解码 parser。
pub(crate) struct InnerKindParser {
    state_: InnerKindDecodeState,
    output_: Option<InnerKind>,
}

impl InnerKindParser {
    pub(crate) fn new_() -> Self {
        Self {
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
                if count != UNION_ARITY {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = InnerKindDecodeState::Tag;
                Ok(DecodeAction::NeedVariantTag {
                    tag_width: Self::TAG_WIDTH,
                })
            }
            (InnerKindDecodeState::Tag, TokenEvent::VariantTag(INNER_KIND_TAG_A)) => {
                self.state_ = InnerKindDecodeState::AValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::Unit,
                })
            }
            (InnerKindDecodeState::Tag, TokenEvent::VariantTag(INNER_KIND_TAG_B)) => {
                self.state_ = InnerKindDecodeState::BValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (InnerKindDecodeState::Tag, TokenEvent::VariantTag(_)) => {
                Err(TrMessageError::UnknownVariant)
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
            (InnerKindDecodeState::UnionEnd, TokenEvent::SeqEnd) => {
                self.state_ = InnerKindDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(mut self) -> Result<InnerKind, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerKindEncodeState {
    Start,
    Tag,
    AValue,
    BValue,
    UnionEnd,
    Done,
}

/// `InnerKind` 的编码 generator。
pub(crate) struct InnerKindGen<'v> {
    value_: &'v InnerKind,
    state_: InnerKindEncodeState,
}

impl<'v> InnerKindGen<'v> {
    pub(crate) fn new_(value: &'v InnerKind) -> Self {
        Self {
            value_: value,
            state_: InnerKindEncodeState::Start,
        }
    }
}

impl<'v> TrMessageEncoder for InnerKindGen<'v> {
    const TAG_WIDTH: TagWidth = INNER_KIND_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction {
        match self.state_ {
            InnerKindEncodeState::Start => EncodeAction::WriteSeqBegin { count: UNION_ARITY },
            InnerKindEncodeState::Tag => EncodeAction::WriteVariantTag {
                tag: match self.value_ {
                    InnerKind::A => INNER_KIND_TAG_A,
                    InnerKind::B(_) => INNER_KIND_TAG_B,
                },
                width: Self::TAG_WIDTH,
            },
            InnerKindEncodeState::AValue => EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            },
            InnerKindEncodeState::BValue => match self.value_ {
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
        self.state_ = match (self.state_, ack) {
            (InnerKindEncodeState::Start, EncodeAck::SeqBegin) => InnerKindEncodeState::Tag,
            (InnerKindEncodeState::Tag, EncodeAck::VariantTag) => match self.value_ {
                InnerKind::A => InnerKindEncodeState::AValue,
                InnerKind::B(_) => InnerKindEncodeState::BValue,
            },
            (InnerKindEncodeState::AValue, EncodeAck::Value) => InnerKindEncodeState::UnionEnd,
            (InnerKindEncodeState::BValue, EncodeAck::Value) => InnerKindEncodeState::UnionEnd,
            (InnerKindEncodeState::UnionEnd, EncodeAck::SeqEnd) => InnerKindEncodeState::Done,
            (state, _) => state,
        };
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// Kind：enum 父机（含 struct payload / enum payload 子机）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindDecodeState {
    Start,
    Tag,
    NumValue,
    NestedActive,
    DeepActive,
    UnionEnd,
    Done,
}

/// `Kind` 的解码 parser；`Nested` 时持有 `InnerParser`，`Deep` 时持有
/// `InnerKindParser`。
pub(crate) struct KindParser {
    state_: KindDecodeState,
    output_: Option<Kind>,
    inner_: Option<InnerParser>,
    inner_kind_: Option<InnerKindParser>,
}

impl KindParser {
    pub(crate) fn new_() -> Self {
        Self {
            state_: KindDecodeState::Start,
            output_: None,
            inner_: None,
            inner_kind_: None,
        }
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
                if count != UNION_ARITY {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = KindDecodeState::Tag;
                Ok(DecodeAction::NeedVariantTag {
                    tag_width: Self::TAG_WIDTH,
                })
            }
            (KindDecodeState::Tag, TokenEvent::VariantTag(KIND_TAG_NUM)) => {
                self.state_ = KindDecodeState::NumValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (KindDecodeState::Tag, TokenEvent::VariantTag(KIND_TAG_NESTED)) => {
                let child = InnerParser::new_();
                let action = child.start();
                self.inner_ = Some(child);
                self.state_ = KindDecodeState::NestedActive;
                Ok(action)
            }
            (KindDecodeState::Tag, TokenEvent::VariantTag(KIND_TAG_DEEP)) => {
                let child = InnerKindParser::new_();
                let action = child.start();
                self.inner_kind_ = Some(child);
                self.state_ = KindDecodeState::DeepActive;
                Ok(action)
            }
            (KindDecodeState::Tag, TokenEvent::VariantTag(_)) => {
                Err(TrMessageError::UnknownVariant)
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
            // 子机 Done 是内部信号：父机拦截、取回 Output，然后继续自己的收尾。
            (KindDecodeState::NestedActive, event) => {
                let child = self
                    .inner_
                    .as_mut()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let action = child.on_event(event)?;
                if action != DecodeAction::Done {
                    return Ok(action);
                }
                let child = self.inner_.take().ok_or(TrMessageError::UnexpectedToken)?;
                let value = child.finish().map_err(|_| TrMessageError::MissingField)?;
                self.output_ = Some(Kind::Nested(value));
                self.state_ = KindDecodeState::UnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (KindDecodeState::DeepActive, event) => {
                let child = self
                    .inner_kind_
                    .as_mut()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let action = child.on_event(event)?;
                if action != DecodeAction::Done {
                    return Ok(action);
                }
                let child = self
                    .inner_kind_
                    .take()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                let value = child.finish().map_err(|_| TrMessageError::MissingField)?;
                self.output_ = Some(Kind::Deep(value));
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

    fn finish(mut self) -> Result<Kind, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindEncodeState {
    Start,
    Tag,
    NumValue,
    NestedBegin,
    NestedActive,
    DeepBegin,
    DeepActive,
    UnionEnd,
    Done,
}

/// `Kind` 的编码 generator。
pub(crate) struct KindGen<'v> {
    value_: &'v Kind,
    state_: KindEncodeState,
    inner_: Option<InnerGen<'v>>,
    inner_kind_: Option<InnerKindGen<'v>>,
}

impl<'v> KindGen<'v> {
    pub(crate) fn new_(value: &'v Kind) -> Self {
        Self {
            value_: value,
            state_: KindEncodeState::Start,
            inner_: None,
            inner_kind_: None,
        }
    }
}

impl<'v> TrMessageEncoder for KindGen<'v> {
    const TAG_WIDTH: TagWidth = KIND_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction {
        match self.state_ {
            KindEncodeState::Start => EncodeAction::WriteSeqBegin { count: UNION_ARITY },
            KindEncodeState::Tag => EncodeAction::WriteVariantTag {
                tag: match self.value_ {
                    Kind::Num(_) => KIND_TAG_NUM,
                    Kind::Nested(_) => KIND_TAG_NESTED,
                    Kind::Deep(_) => KIND_TAG_DEEP,
                },
                width: Self::TAG_WIDTH,
            },
            KindEncodeState::NumValue => match self.value_ {
                Kind::Num(value) => EncodeAction::WriteValue {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(*value),
                },
                _ => unreachable!("NumValue 状态只服务于 Num variant"),
            },
            KindEncodeState::NestedBegin => match self.value_ {
                Kind::Nested(inner) => {
                    let mut child = InnerGen::new_(inner);
                    let action = child.next();
                    self.inner_ = Some(child);
                    self.state_ = KindEncodeState::NestedActive;
                    action
                }
                _ => unreachable!("NestedBegin 状态只服务于 Nested variant"),
            },
            KindEncodeState::NestedActive => {
                let child = match self.inner_.as_mut() {
                    Some(child) => child,
                    None => return EncodeAction::Done,
                };
                let action = child.next();
                if action != EncodeAction::Done {
                    action
                } else {
                    self.state_ = KindEncodeState::UnionEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            KindEncodeState::DeepBegin => match self.value_ {
                Kind::Deep(inner_kind) => {
                    let mut child = InnerKindGen::new_(inner_kind);
                    let action = child.next();
                    self.inner_kind_ = Some(child);
                    self.state_ = KindEncodeState::DeepActive;
                    action
                }
                _ => unreachable!("DeepBegin 状态只服务于 Deep variant"),
            },
            KindEncodeState::DeepActive => {
                let child = match self.inner_kind_.as_mut() {
                    Some(child) => child,
                    None => return EncodeAction::Done,
                };
                let action = child.next();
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
        self.state_ = match (self.state_, ack) {
            (KindEncodeState::Start, EncodeAck::SeqBegin) => KindEncodeState::Tag,
            (KindEncodeState::Tag, EncodeAck::VariantTag) => match self.value_ {
                Kind::Num(_) => KindEncodeState::NumValue,
                Kind::Nested(_) => KindEncodeState::NestedBegin,
                Kind::Deep(_) => KindEncodeState::DeepBegin,
            },
            (KindEncodeState::NumValue, EncodeAck::Value) => KindEncodeState::UnionEnd,
            (KindEncodeState::NestedActive, ack) => {
                if let Some(child) = self.inner_.as_mut() {
                    child.ack(ack);
                }
                self.state_
            }
            (KindEncodeState::DeepActive, ack) => {
                if let Some(child) = self.inner_kind_.as_mut() {
                    child.ack(ack);
                }
                self.state_
            }
            (KindEncodeState::UnionEnd, EncodeAck::SeqEnd) => KindEncodeState::Done,
            (state, _) => state,
        };
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// Outer：顶层结构体
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OuterDecodeState {
    Start,
    Fields,
    IdValue,
    KindActive,
    ItemsBegin,
    ItemsElem,
    ItemsEnd,
    MetaActive,
    Done,
}

/// `Outer` 的解码 parser（顶层产品机的用户类型专属部分）。
pub(crate) struct OuterParser {
    state_: OuterDecodeState,
    seen_: [bool; OUTER_FIELD_COUNT],
    id_: Option<u64>,
    kind_value_: Option<Kind>,
    kind_: Option<KindParser>,
    items_: Vec<u64>,
    items_left_: usize,
    meta_value_: Option<Inner>,
    meta_: Option<InnerParser>,
    output_: Option<Outer>,
}

impl OuterParser {
    pub(crate) fn new_() -> Self {
        Self {
            state_: OuterDecodeState::Start,
            seen_: [false; OUTER_FIELD_COUNT],
            id_: None,
            kind_value_: None,
            kind_: None,
            items_: Vec::new(),
            items_left_: 0usize,
            meta_value_: None,
            meta_: None,
            output_: None,
        }
    }

    fn take_field_(&mut self, index: usize) -> Result<(), TrMessageError> {
        if self.seen_[index] {
            return Err(TrMessageError::DuplicateField);
        }
        self.seen_[index] = true;
        Ok(())
    }
}

impl TrMessageDecoder for OuterParser {
    type Output = Outer;

    const TAG_WIDTH: TagWidth = OUTER_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (OuterDecodeState::Start, TokenEvent::StructBegin { count }) => {
                if count != OUTER_FIELD_COUNT {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = OuterDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (OuterDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Tag(tag))) => match tag {
                OUTER_TAG_ID => {
                    self.take_field_(OUTER_FIELD_ID)?;
                    self.state_ = OuterDecodeState::IdValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
                OUTER_TAG_KIND => {
                    self.take_field_(OUTER_FIELD_KIND)?;
                    let child = KindParser::new_();
                    let action = child.start();
                    self.kind_ = Some(child);
                    self.state_ = OuterDecodeState::KindActive;
                    Ok(action)
                }
                OUTER_TAG_ITEMS => {
                    self.take_field_(OUTER_FIELD_ITEMS)?;
                    self.state_ = OuterDecodeState::ItemsBegin;
                    Ok(DecodeAction::NeedSeqBegin)
                }
                OUTER_TAG_META => {
                    self.take_field_(OUTER_FIELD_META)?;
                    let child = InnerParser::new_();
                    let action = child.start();
                    self.meta_ = Some(child);
                    self.state_ = OuterDecodeState::MetaActive;
                    Ok(action)
                }
                _ => Err(TrMessageError::UnknownField),
            },
            (
                OuterDecodeState::IdValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                self.state_ = OuterDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (OuterDecodeState::IdValue, TokenEvent::Value { .. }) => Err(TrMessageError::WrongType),
            (OuterDecodeState::KindActive, event) => {
                let child = self.kind_.as_mut().ok_or(TrMessageError::UnexpectedToken)?;
                let action = child.on_event(event)?;
                if action != DecodeAction::Done {
                    return Ok(action);
                }
                let child = self.kind_.take().ok_or(TrMessageError::UnexpectedToken)?;
                self.kind_value_ = Some(child.finish().map_err(|_| TrMessageError::MissingField)?);
                self.state_ = OuterDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (OuterDecodeState::ItemsBegin, TokenEvent::SeqBegin { count }) => {
                self.items_left_ = count;
                if count == 0usize {
                    self.state_ = OuterDecodeState::ItemsEnd;
                    Ok(DecodeAction::NeedSeqEnd)
                } else {
                    self.state_ = OuterDecodeState::ItemsElem;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
            }
            (
                OuterDecodeState::ItemsElem,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.items_.push(value);
                self.items_left_ -= 1usize;
                if self.items_left_ == 0usize {
                    self.state_ = OuterDecodeState::ItemsEnd;
                    Ok(DecodeAction::NeedSeqEnd)
                } else {
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
            }
            (OuterDecodeState::ItemsElem, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (OuterDecodeState::ItemsEnd, TokenEvent::SeqEnd) => {
                self.state_ = OuterDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (OuterDecodeState::MetaActive, event) => {
                let child = self.meta_.as_mut().ok_or(TrMessageError::UnexpectedToken)?;
                let action = child.on_event(event)?;
                if action != DecodeAction::Done {
                    return Ok(action);
                }
                let child = self.meta_.take().ok_or(TrMessageError::UnexpectedToken)?;
                self.meta_value_ = Some(child.finish().map_err(|_| TrMessageError::MissingField)?);
                self.state_ = OuterDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (OuterDecodeState::Fields, TokenEvent::StructEnd) => {
                if self.seen_.iter().any(|seen| !seen) {
                    return Err(TrMessageError::MissingField);
                }
                let id = self.id_.take().ok_or(TrMessageError::MissingField)?;
                let kind = self
                    .kind_value_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                let items = core::mem::take(&mut self.items_);
                let meta = self
                    .meta_value_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Outer {
                    id,
                    kind,
                    items,
                    meta,
                });
                self.state_ = OuterDecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(mut self) -> Result<Outer, Self> {
        match self.output_.take() {
            Some(output) => Ok(output),
            None => Err(self),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OuterEncodeState {
    Start,
    Fields,
    KindActive,
    KindFieldEnd,
    ItemsBegin,
    ItemsElem,
    ItemsEnd,
    MetaActive,
    MetaFieldEnd,
    OuterEnd,
    Done,
}

/// `Outer` 的编码 generator。
pub(crate) struct OuterGen<'v> {
    value_: &'v Outer,
    state_: OuterEncodeState,
    cursor_: usize,
    items_index_: usize,
    kind_: Option<KindGen<'v>>,
    meta_: Option<InnerGen<'v>>,
}

impl<'v> OuterGen<'v> {
    pub(crate) fn new_(value: &'v Outer) -> Self {
        Self {
            value_: value,
            state_: OuterEncodeState::Start,
            cursor_: 0usize,
            items_index_: 0usize,
            kind_: None,
            meta_: None,
        }
    }
}

impl<'v> TrMessageEncoder for OuterGen<'v> {
    const TAG_WIDTH: TagWidth = OUTER_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction {
        match self.state_ {
            OuterEncodeState::Start => EncodeAction::WriteStructBegin {
                count: OUTER_FIELD_COUNT,
                key_width: Self::TAG_WIDTH,
            },
            OuterEncodeState::Fields => match self.cursor_ {
                OUTER_FIELD_ID => EncodeAction::WriteField {
                    field: outer_field_ref_(OUTER_FIELD_ID),
                    key_width: Self::TAG_WIDTH,
                    kind: TokenKind::U64,
                    value: ValueRef::U64(self.value_.id),
                },
                OUTER_FIELD_KIND => EncodeAction::WriteFieldBegin {
                    field: outer_field_ref_(OUTER_FIELD_KIND),
                    key_width: Self::TAG_WIDTH,
                },
                OUTER_FIELD_ITEMS => EncodeAction::WriteFieldBegin {
                    field: outer_field_ref_(OUTER_FIELD_ITEMS),
                    key_width: Self::TAG_WIDTH,
                },
                OUTER_FIELD_META => EncodeAction::WriteFieldBegin {
                    field: outer_field_ref_(OUTER_FIELD_META),
                    key_width: Self::TAG_WIDTH,
                },
                _ => {
                    self.state_ = OuterEncodeState::OuterEnd;
                    EncodeAction::WriteStructEnd
                }
            },
            OuterEncodeState::KindActive => {
                let child = match self.kind_.as_mut() {
                    Some(child) => child,
                    None => return EncodeAction::Done,
                };
                let action = child.next();
                if action != EncodeAction::Done {
                    action
                } else {
                    self.state_ = OuterEncodeState::KindFieldEnd;
                    EncodeAction::WriteFieldEnd
                }
            }
            OuterEncodeState::KindFieldEnd => EncodeAction::WriteFieldEnd,
            OuterEncodeState::ItemsBegin => EncodeAction::WriteSeqBegin {
                count: self.value_.items.len(),
            },
            OuterEncodeState::ItemsElem => {
                if self.items_index_ < self.value_.items.len() {
                    let value = self.value_.items[self.items_index_];
                    EncodeAction::WriteValue {
                        kind: TokenKind::U64,
                        value: ValueRef::U64(value),
                    }
                } else {
                    self.state_ = OuterEncodeState::ItemsEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            OuterEncodeState::ItemsEnd => EncodeAction::WriteFieldEnd,
            OuterEncodeState::MetaActive => {
                let child = match self.meta_.as_mut() {
                    Some(child) => child,
                    None => return EncodeAction::Done,
                };
                let action = child.next();
                if action != EncodeAction::Done {
                    action
                } else {
                    self.state_ = OuterEncodeState::MetaFieldEnd;
                    EncodeAction::WriteFieldEnd
                }
            }
            OuterEncodeState::MetaFieldEnd => EncodeAction::WriteFieldEnd,
            OuterEncodeState::OuterEnd => EncodeAction::WriteStructEnd,
            OuterEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (OuterEncodeState::Start, EncodeAck::StructBegin) => {
                self.state_ = OuterEncodeState::Fields;
                self.cursor_ = 0usize;
            }
            (OuterEncodeState::Fields, EncodeAck::Field) => {
                self.cursor_ += 1usize;
            }
            (OuterEncodeState::Fields, EncodeAck::FieldBegin) => match self.cursor_ {
                OUTER_FIELD_KIND => {
                    self.kind_ = Some(KindGen::new_(&self.value_.kind));
                    self.state_ = OuterEncodeState::KindActive;
                }
                OUTER_FIELD_ITEMS => {
                    self.state_ = OuterEncodeState::ItemsBegin;
                }
                OUTER_FIELD_META => {
                    self.meta_ = Some(InnerGen::new_(&self.value_.meta));
                    self.state_ = OuterEncodeState::MetaActive;
                }
                _ => {}
            },
            (OuterEncodeState::KindActive, ack) => {
                if let Some(child) = self.kind_.as_mut() {
                    child.ack(ack);
                }
            }
            (OuterEncodeState::KindFieldEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = OUTER_FIELD_KIND + 1usize;
                self.state_ = OuterEncodeState::Fields;
            }
            (OuterEncodeState::ItemsBegin, EncodeAck::SeqBegin) => {
                self.items_index_ = 0usize;
                self.state_ = OuterEncodeState::ItemsElem;
            }
            (OuterEncodeState::ItemsElem, EncodeAck::Value) => {
                self.items_index_ += 1usize;
            }
            (OuterEncodeState::ItemsEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = OUTER_FIELD_ITEMS + 1usize;
                self.state_ = OuterEncodeState::Fields;
            }
            (OuterEncodeState::MetaActive, ack) => {
                if let Some(child) = self.meta_.as_mut() {
                    child.ack(ack);
                }
            }
            (OuterEncodeState::MetaFieldEnd, EncodeAck::FieldEnd) => {
                self.cursor_ = OUTER_FIELD_META + 1usize;
                self.state_ = OuterEncodeState::Fields;
            }
            (OuterEncodeState::OuterEnd, EncodeAck::StructEnd) => {
                self.state_ = OuterEncodeState::Done;
            }
            (state, _) => {
                self.state_ = state;
            }
        }
    }
}
