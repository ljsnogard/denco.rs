//! 方案 B：扁平 state enum + 显式栈。
//!
//! 整个顶层消息图的全部阶段摊进一个 `FlatDecodeState` / `FlatEncodeState`；
//! 嵌套站点通过显式 `Vec` 栈保存恢复状态。`Inner` 出现两次（`Kind::Nested`
//! payload 与 `Outer::meta` 字段），两处复用同一组 `InnerField` 状态，靠栈
//! 区分返回位置——这是扁平方案相对「每站点固定状态」的收益。
//!
//! 代价：宽度与站点语义对该类型图是硬编码的；`Kind` / `Inner` / `InnerKind`
//! 不再是可独立复用的机器。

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

/// `Inner` 的两个复用站点。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerSite {
    KindPayload,
    MetaField,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码：一个扁平 parser
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlatDecodeState {
    Start,
    OuterField,
    OuterIdValue,
    KindSeqBegin,
    KindTag,
    KindNumValue,
    KindNestedBegin,
    KindDeepBegin,
    KindUnionEnd,
    InnerField,
    InnerCodeValue,
    ItemsSeqBegin,
    ItemsValue,
    ItemsEnd,
    IkTag,
    IkAValue,
    IkBValue,
    IkUnionEnd,
    MetaBegin,
    Done,
}

/// 整个消息图的扁平解码 parser。
pub(crate) struct FlatParser {
    state_: FlatDecodeState,
    // 恢复状态 + 站点：Inner 状态在两处复用。
    stack_: Vec<(FlatDecodeState, InnerSite)>,
    seen_: [bool; OUTER_FIELD_COUNT],
    id_: Option<u64>,
    kind_value_: Option<Kind>,
    items_: Vec<u64>,
    items_left_: usize,
    inner_code_: Option<u64>,
    ik_value_: Option<InnerKind>,
    meta_value_: Option<Inner>,
    output_: Option<Outer>,
}

impl FlatParser {
    pub(crate) fn new_() -> Self {
        Self {
            state_: FlatDecodeState::Start,
            stack_: Vec::new(),
            seen_: [false; OUTER_FIELD_COUNT],
            id_: None,
            kind_value_: None,
            items_: Vec::new(),
            items_left_: 0usize,
            inner_code_: None,
            ik_value_: None,
            meta_value_: None,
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

    fn enter_inner_(&mut self, resume: FlatDecodeState, site: InnerSite) {
        self.inner_code_ = None;
        self.stack_.push((resume, site));
        self.state_ = FlatDecodeState::InnerField;
    }
}

impl TrMessageDecoder for FlatParser {
    type Output = Outer;

    const TAG_WIDTH: TagWidth = OUTER_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (FlatDecodeState::Start, TokenEvent::StructBegin { count }) => {
                if count != OUTER_FIELD_COUNT {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = FlatDecodeState::OuterField;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (FlatDecodeState::OuterField, TokenEvent::FieldKey(FieldKey::Tag(tag))) => match tag {
                OUTER_TAG_ID => {
                    self.take_field_(OUTER_FIELD_ID)?;
                    self.state_ = FlatDecodeState::OuterIdValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
                OUTER_TAG_KIND => {
                    self.take_field_(OUTER_FIELD_KIND)?;
                    self.state_ = FlatDecodeState::KindSeqBegin;
                    Ok(DecodeAction::NeedSeqBegin)
                }
                OUTER_TAG_ITEMS => {
                    self.take_field_(OUTER_FIELD_ITEMS)?;
                    self.state_ = FlatDecodeState::ItemsSeqBegin;
                    Ok(DecodeAction::NeedSeqBegin)
                }
                OUTER_TAG_META => {
                    self.take_field_(OUTER_FIELD_META)?;
                    self.state_ = FlatDecodeState::MetaBegin;
                    Ok(DecodeAction::NeedStructBegin {
                        key_width: INNER_TAG_WIDTH,
                    })
                }
                _ => Err(TrMessageError::UnknownField),
            },
            (
                FlatDecodeState::OuterIdValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                self.state_ = FlatDecodeState::OuterField;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (FlatDecodeState::OuterIdValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (FlatDecodeState::KindSeqBegin, TokenEvent::SeqBegin { count }) => {
                if count != UNION_ARITY {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = FlatDecodeState::KindTag;
                Ok(DecodeAction::NeedVariantTag {
                    tag_width: KIND_TAG_WIDTH,
                })
            }
            (FlatDecodeState::KindTag, TokenEvent::VariantTag(KIND_TAG_NUM)) => {
                self.state_ = FlatDecodeState::KindNumValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (FlatDecodeState::KindTag, TokenEvent::VariantTag(KIND_TAG_NESTED)) => {
                self.state_ = FlatDecodeState::KindNestedBegin;
                Ok(DecodeAction::NeedStructBegin {
                    key_width: INNER_TAG_WIDTH,
                })
            }
            (FlatDecodeState::KindTag, TokenEvent::VariantTag(KIND_TAG_DEEP)) => {
                self.state_ = FlatDecodeState::KindDeepBegin;
                Ok(DecodeAction::NeedSeqBegin)
            }
            (FlatDecodeState::KindTag, TokenEvent::VariantTag(_)) => {
                Err(TrMessageError::UnknownVariant)
            }
            (
                FlatDecodeState::KindNumValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.kind_value_ = Some(Kind::Num(value));
                self.state_ = FlatDecodeState::KindUnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (FlatDecodeState::KindNumValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (FlatDecodeState::KindNestedBegin, TokenEvent::StructBegin { count }) => {
                if count != INNER_FIELD_COUNT {
                    return Err(TrMessageError::CountMismatch);
                }
                self.enter_inner_(FlatDecodeState::KindUnionEnd, InnerSite::KindPayload);
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (FlatDecodeState::KindDeepBegin, TokenEvent::SeqBegin { count }) => {
                if count != UNION_ARITY {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = FlatDecodeState::IkTag;
                Ok(DecodeAction::NeedVariantTag {
                    tag_width: INNER_KIND_TAG_WIDTH,
                })
            }
            (FlatDecodeState::IkTag, TokenEvent::VariantTag(INNER_KIND_TAG_A)) => {
                self.state_ = FlatDecodeState::IkAValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::Unit,
                })
            }
            (FlatDecodeState::IkTag, TokenEvent::VariantTag(INNER_KIND_TAG_B)) => {
                self.state_ = FlatDecodeState::IkBValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (FlatDecodeState::IkTag, TokenEvent::VariantTag(_)) => {
                Err(TrMessageError::UnknownVariant)
            }
            (
                FlatDecodeState::IkAValue,
                TokenEvent::Value {
                    kind: TokenKind::Unit,
                    value: Value::Null,
                },
            ) => {
                self.ik_value_ = Some(InnerKind::A);
                self.state_ = FlatDecodeState::IkUnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (
                FlatDecodeState::IkBValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.ik_value_ = Some(InnerKind::B(value));
                self.state_ = FlatDecodeState::IkUnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (FlatDecodeState::IkUnionEnd, TokenEvent::SeqEnd) => {
                let inner_kind = self.ik_value_.take().ok_or(TrMessageError::MissingField)?;
                self.kind_value_ = Some(Kind::Deep(inner_kind));
                self.state_ = FlatDecodeState::KindUnionEnd;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (FlatDecodeState::KindUnionEnd, TokenEvent::SeqEnd) => {
                self.state_ = FlatDecodeState::OuterField;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (FlatDecodeState::InnerField, TokenEvent::FieldKey(FieldKey::Tag(INNER_TAG_CODE))) => {
                if self.inner_code_.is_some() {
                    return Err(TrMessageError::DuplicateField);
                }
                self.inner_code_ = Some(0u64); // 占位，值到达后覆盖
                self.state_ = FlatDecodeState::InnerCodeValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (FlatDecodeState::InnerField, TokenEvent::FieldKey(FieldKey::Tag(_))) => {
                Err(TrMessageError::UnknownField)
            }
            (
                FlatDecodeState::InnerCodeValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.inner_code_ = Some(value);
                self.state_ = FlatDecodeState::InnerField;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (FlatDecodeState::InnerCodeValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (FlatDecodeState::InnerField, TokenEvent::StructEnd) => {
                let code = self
                    .inner_code_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                let (resume, site) = self.stack_.pop().ok_or(TrMessageError::UnexpectedToken)?;
                let inner = Inner { code };
                match site {
                    InnerSite::KindPayload => {
                        self.kind_value_ = Some(Kind::Nested(inner));
                        self.state_ = resume;
                        Ok(DecodeAction::NeedSeqEnd)
                    }
                    InnerSite::MetaField => {
                        self.meta_value_ = Some(inner);
                        self.state_ = resume;
                        Ok(DecodeAction::NeedFieldOrEnd)
                    }
                }
            }
            (FlatDecodeState::ItemsSeqBegin, TokenEvent::SeqBegin { count }) => {
                self.items_left_ = count;
                if count == 0usize {
                    self.state_ = FlatDecodeState::ItemsEnd;
                    Ok(DecodeAction::NeedSeqEnd)
                } else {
                    self.state_ = FlatDecodeState::ItemsValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
            }
            (
                FlatDecodeState::ItemsValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(value),
                },
            ) => {
                self.items_.push(value);
                self.items_left_ -= 1usize;
                if self.items_left_ == 0usize {
                    self.state_ = FlatDecodeState::ItemsEnd;
                    Ok(DecodeAction::NeedSeqEnd)
                } else {
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
            }
            (FlatDecodeState::ItemsValue, TokenEvent::Value { .. }) => {
                Err(TrMessageError::WrongType)
            }
            (FlatDecodeState::ItemsEnd, TokenEvent::SeqEnd) => {
                self.state_ = FlatDecodeState::OuterField;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (FlatDecodeState::MetaBegin, TokenEvent::StructBegin { count }) => {
                if count != INNER_FIELD_COUNT {
                    return Err(TrMessageError::CountMismatch);
                }
                self.enter_inner_(FlatDecodeState::OuterField, InnerSite::MetaField);
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (FlatDecodeState::OuterField, TokenEvent::StructEnd) => {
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
                self.state_ = FlatDecodeState::Done;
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码：一个扁平 generator
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlatEncodeState {
    Start,
    OuterField,
    KindSeqBegin,
    KindTag,
    KindNumValue,
    KindNestedBegin,
    KindUnionEnd,
    KindFieldEnd,
    InnerField,
    ItemsBegin,
    ItemsElem,
    ItemsEnd,
    IkSeqBegin,
    IkTag,
    IkAValue,
    IkBValue,
    IkUnionEnd,
    MetaBegin,
    MetaFieldEnd,
    OuterEnd,
    Done,
}

/// 整个消息图的扁平编码 generator。
pub(crate) struct FlatGen<'v> {
    value_: &'v Outer,
    state_: FlatEncodeState,
    // Inner 状态在两处复用；栈保存恢复状态。
    stack_: Vec<FlatEncodeState>,
    outer_cursor_: usize,
    items_index_: usize,
    inner_cursor_: usize,
}

impl<'v> FlatGen<'v> {
    pub(crate) fn new_(value: &'v Outer) -> Self {
        Self {
            value_: value,
            state_: FlatEncodeState::Start,
            stack_: Vec::new(),
            outer_cursor_: 0usize,
            items_index_: 0usize,
            inner_cursor_: 0usize,
        }
    }

    /// 进入复用的 `Inner` 状态：压入恢复状态并切到 `InnerField`。
    /// 返回动作（`WriteStructBegin`）由调用点给出，ack 时状态已在 `InnerField`。
    fn enter_inner_(&mut self, resume: FlatEncodeState) {
        self.inner_cursor_ = 0usize;
        self.stack_.push(resume);
        self.state_ = FlatEncodeState::InnerField;
    }
}

impl<'v> TrMessageEncoder for FlatGen<'v> {
    const TAG_WIDTH: TagWidth = OUTER_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction {
        match self.state_ {
            FlatEncodeState::Start => EncodeAction::WriteStructBegin {
                count: OUTER_FIELD_COUNT,
                key_width: Self::TAG_WIDTH,
            },
            FlatEncodeState::OuterField => match self.outer_cursor_ {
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
                    self.state_ = FlatEncodeState::OuterEnd;
                    EncodeAction::WriteStructEnd
                }
            },
            FlatEncodeState::KindSeqBegin => EncodeAction::WriteSeqBegin { count: UNION_ARITY },
            FlatEncodeState::KindTag => EncodeAction::WriteVariantTag {
                tag: match self.value_.kind {
                    Kind::Num(_) => KIND_TAG_NUM,
                    Kind::Nested(_) => KIND_TAG_NESTED,
                    Kind::Deep(_) => KIND_TAG_DEEP,
                },
                width: KIND_TAG_WIDTH,
            },
            FlatEncodeState::KindNumValue => match self.value_.kind {
                Kind::Num(value) => EncodeAction::WriteValue {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
                _ => unreachable!("KindNumValue 状态只服务于 Num variant"),
            },
            FlatEncodeState::KindNestedBegin => {
                self.enter_inner_(FlatEncodeState::KindUnionEnd);
                EncodeAction::WriteStructBegin {
                    count: INNER_FIELD_COUNT,
                    key_width: INNER_TAG_WIDTH,
                }
            }
            FlatEncodeState::KindUnionEnd => {
                self.state_ = FlatEncodeState::KindFieldEnd;
                EncodeAction::WriteSeqEnd
            }
            FlatEncodeState::KindFieldEnd => EncodeAction::WriteFieldEnd,
            FlatEncodeState::InnerField => {
                if self.inner_cursor_ < INNER_FIELD_COUNT {
                    let inner = match self.inner_site_() {
                        Some(inner) => inner,
                        None => return EncodeAction::Done,
                    };
                    EncodeAction::WriteField {
                        field: inner_field_ref_(INNER_FIELD_CODE),
                        key_width: INNER_TAG_WIDTH,
                        kind: TokenKind::U64,
                        value: ValueRef::U64(inner.code),
                    }
                } else {
                    EncodeAction::WriteStructEnd
                }
            }
            FlatEncodeState::ItemsBegin => EncodeAction::WriteSeqBegin {
                count: self.value_.items.len(),
            },
            FlatEncodeState::ItemsElem => {
                if self.items_index_ < self.value_.items.len() {
                    let value = self.value_.items[self.items_index_];
                    EncodeAction::WriteValue {
                        kind: TokenKind::U64,
                        value: ValueRef::U64(value),
                    }
                } else {
                    self.state_ = FlatEncodeState::ItemsEnd;
                    EncodeAction::WriteSeqEnd
                }
            }
            FlatEncodeState::ItemsEnd => EncodeAction::WriteFieldEnd,
            FlatEncodeState::IkSeqBegin => EncodeAction::WriteSeqBegin { count: UNION_ARITY },
            FlatEncodeState::IkTag => EncodeAction::WriteVariantTag {
                tag: match self.inner_kind_value_() {
                    Some(InnerKind::A) => INNER_KIND_TAG_A,
                    Some(InnerKind::B(_)) => INNER_KIND_TAG_B,
                    None => return EncodeAction::Done,
                },
                width: INNER_KIND_TAG_WIDTH,
            },
            FlatEncodeState::IkAValue => EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            },
            FlatEncodeState::IkBValue => match self.inner_kind_value_() {
                Some(InnerKind::B(value)) => EncodeAction::WriteValue {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(*value),
                },
                _ => unreachable!("IkBValue 状态只服务于 B variant"),
            },
            FlatEncodeState::IkUnionEnd => {
                self.state_ = FlatEncodeState::KindUnionEnd;
                EncodeAction::WriteSeqEnd
            }
            FlatEncodeState::MetaBegin => {
                self.enter_inner_(FlatEncodeState::MetaFieldEnd);
                EncodeAction::WriteStructBegin {
                    count: INNER_FIELD_COUNT,
                    key_width: INNER_TAG_WIDTH,
                }
            }
            FlatEncodeState::MetaFieldEnd => EncodeAction::WriteFieldEnd,
            FlatEncodeState::OuterEnd => EncodeAction::WriteStructEnd,
            FlatEncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (FlatEncodeState::Start, EncodeAck::StructBegin) => {
                self.outer_cursor_ = 0usize;
                self.state_ = FlatEncodeState::OuterField;
            }
            (FlatEncodeState::OuterField, EncodeAck::Field) => {
                self.outer_cursor_ += 1usize;
            }
            (FlatEncodeState::OuterField, EncodeAck::FieldBegin) => match self.outer_cursor_ {
                OUTER_FIELD_KIND => self.state_ = FlatEncodeState::KindSeqBegin,
                OUTER_FIELD_ITEMS => self.state_ = FlatEncodeState::ItemsBegin,
                OUTER_FIELD_META => self.state_ = FlatEncodeState::MetaBegin,
                _ => {}
            },
            (FlatEncodeState::KindSeqBegin, EncodeAck::SeqBegin) => {
                self.state_ = FlatEncodeState::KindTag;
            }
            (FlatEncodeState::KindTag, EncodeAck::VariantTag) => {
                self.state_ = match self.value_.kind {
                    Kind::Num(_) => FlatEncodeState::KindNumValue,
                    Kind::Nested(_) => FlatEncodeState::KindNestedBegin,
                    Kind::Deep(_) => FlatEncodeState::IkSeqBegin,
                };
            }
            (FlatEncodeState::KindNumValue, EncodeAck::Value) => {
                self.state_ = FlatEncodeState::KindUnionEnd;
            }
            (FlatEncodeState::InnerField, EncodeAck::Field) => {
                self.inner_cursor_ += 1usize;
            }
            (FlatEncodeState::InnerField, EncodeAck::StructEnd) => {
                self.state_ = self.stack_.pop().unwrap_or(FlatEncodeState::OuterEnd);
            }
            (FlatEncodeState::KindFieldEnd, EncodeAck::FieldEnd) => {
                self.outer_cursor_ = OUTER_FIELD_KIND + 1usize;
                self.state_ = FlatEncodeState::OuterField;
            }
            (FlatEncodeState::ItemsBegin, EncodeAck::SeqBegin) => {
                self.items_index_ = 0usize;
                self.state_ = FlatEncodeState::ItemsElem;
            }
            (FlatEncodeState::ItemsElem, EncodeAck::Value) => {
                self.items_index_ += 1usize;
            }
            (FlatEncodeState::ItemsEnd, EncodeAck::FieldEnd) => {
                self.outer_cursor_ = OUTER_FIELD_ITEMS + 1usize;
                self.state_ = FlatEncodeState::OuterField;
            }
            (FlatEncodeState::IkSeqBegin, EncodeAck::SeqBegin) => {
                self.state_ = FlatEncodeState::IkTag;
            }
            (FlatEncodeState::IkTag, EncodeAck::VariantTag) => {
                self.state_ = match self.inner_kind_value_() {
                    Some(InnerKind::A) => FlatEncodeState::IkAValue,
                    Some(InnerKind::B(_)) => FlatEncodeState::IkBValue,
                    None => FlatEncodeState::IkUnionEnd,
                };
            }
            (FlatEncodeState::IkAValue, EncodeAck::Value) => {
                self.state_ = FlatEncodeState::IkUnionEnd;
            }
            (FlatEncodeState::IkBValue, EncodeAck::Value) => {
                self.state_ = FlatEncodeState::IkUnionEnd;
            }
            (FlatEncodeState::MetaFieldEnd, EncodeAck::FieldEnd) => {
                self.outer_cursor_ = OUTER_FIELD_META + 1usize;
                self.state_ = FlatEncodeState::OuterField;
            }
            (FlatEncodeState::OuterEnd, EncodeAck::StructEnd) => {
                self.state_ = FlatEncodeState::Done;
            }
            (state, _) => {
                self.state_ = state;
            }
        }
    }
}

impl<'v> FlatGen<'v> {
    /// 当前 `Inner` 状态服务的是哪个站点；`Inner` 复用同一组状态。
    fn inner_site_(&self) -> Option<&'v Inner> {
        match self.stack_.last() {
            Some(FlatEncodeState::KindUnionEnd) => match self.value_.kind {
                Kind::Nested(ref inner) => Some(inner),
                _ => None,
            },
            Some(FlatEncodeState::MetaFieldEnd) => Some(&self.value_.meta),
            _ => None,
        }
    }

    fn inner_kind_value_(&self) -> Option<&'v InnerKind> {
        match self.value_.kind {
            Kind::Deep(ref inner_kind) => Some(inner_kind),
            _ => None,
        }
    }
}
