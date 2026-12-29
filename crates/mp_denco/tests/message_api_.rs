//! `abs_denco::message` 公共 API 的协议级集成测试。
//!
//! 本测试回归 A 风格 action/ack 协议：手写 `SampleParser` / `SampleGen`
//! （父机以 `Option<子机>` 组合 enum 子机），用脚本化的 `TokenEvent` 与按动作
//! 类型分派的 `EncodeAck` 驱动，断言动作序列与协议错误。真实 MP/JSON 字节层、
//! 1 字节窗口、sync/async 产品机落地后，在对应 format crate 的测试里再补。
//!
//! Note: this test only exercises the A-style action/ack protocol with hand-written
//! parser/generator drivers; byte-layer and 1-byte window / sync / async product
//! machines will be covered by format-crate tests once they land.

use abs_denco::message::{
    DecodeAction, EncodeAck, EncodeAction, EncodeValue, FieldKey, FieldRef, TagWidth, TokenEvent,
    TokenKind, TrMessageDecoder, TrMessageEncoder, TrMessageError, ValueRef,
};

/// `Sample` 的 `id` 字段 tag（u16 值域）。
const SAMPLE_ID_TAG: u32 = 0x0001;
/// `Sample` 的 `kind` 字段 tag（u16 值域）。
const SAMPLE_KIND_TAG: u32 = 0x0002;
/// `Kind::Unit` 的 variant tag（u32 值域，与字段 tag 独立作用域）。
const KIND_UNIT_TAG: u32 = 0x0011;
/// `Kind::Num` 的 variant tag（u32 值域，与字段 tag 独立作用域）。
const KIND_NUM_TAG: u32 = 0x0012;

/// `Sample` 的字段个数。
const SAMPLE_FIELD_COUNT: usize = 2usize;
/// `Kind` union 的固定 arity：`[variant, payload]`。
const KIND_UNION_ARITY: usize = 2usize;

/// `Sample` 字段名（声明顺序）。
const SAMPLE_FIELD_NAMES: [&str; SAMPLE_FIELD_COUNT] = ["id", "kind"];
/// `Sample` 字段 tag（与 `SAMPLE_FIELD_NAMES` 对齐）。
const SAMPLE_FIELD_TAGS: [u32; SAMPLE_FIELD_COUNT] = [SAMPLE_ID_TAG, SAMPLE_KIND_TAG];
/// `Kind` 的 variant 名（声明顺序）。
const KIND_VARIANT_NAMES: [&str; KIND_UNION_ARITY] = ["Unit", "Num"];

/// 协议级测试用户类型：一个 struct + 一个 enum 字段。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sample {
    id_: u64,
    kind_: Kind,
}

/// 协议级测试 enum：unit / newtype 两个 variant。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Unit,
    Num(u64),
}

/// 构造 `Sample` 第 `index` 个字段的编码侧身份。
fn sample_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index,
        name: SAMPLE_FIELD_NAMES[index],
        tag: SAMPLE_FIELD_TAGS[index],
    }
}

/// 构造 `Sample { id, kind }` 的解码 token 事件脚本。
fn sample_decode_events_(id: u64, kind: Kind) -> Vec<TokenEvent<'static>> {
    let mut events = vec![
        TokenEvent::StructBegin {
            count: Some(SAMPLE_FIELD_COUNT),
        },
        TokenEvent::FieldKey(FieldKey::Tag(SAMPLE_ID_TAG)),
        TokenEvent::Value {
            kind: TokenKind::U64,
            value: ValueRef::U64(id),
        },
        TokenEvent::FieldKey(FieldKey::Tag(SAMPLE_KIND_TAG)),
        TokenEvent::SeqBegin {
            count: Some(KIND_UNION_ARITY),
        },
    ];
    match kind {
        Kind::Unit => {
            events.push(TokenEvent::VariantTag(KIND_UNIT_TAG));
            events.push(TokenEvent::Value {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            });
        }
        Kind::Num(value) => {
            events.push(TokenEvent::VariantTag(KIND_NUM_TAG));
            events.push(TokenEvent::Value {
                kind: TokenKind::U64,
                value: ValueRef::U64(value),
            });
        }
    }
    events.push(TokenEvent::SeqEnd);
    events.push(TokenEvent::StructEnd);
    events
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码：Kind 子机 + Sample 父机
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Kind` 子机状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindDecodeState {
    Start,
    Tag,
    UnitValue,
    NumValue,
    UnionEnd,
    Done,
}

/// `Kind` 解码子机（`TAG_WIDTH = u32`）。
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

    const TAG_WIDTH: TagWidth = TagWidth::U32;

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

/// `Sample` 父机状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleDecodeState {
    Start,
    Fields,
    IdValue,
    KindActive,
    Done,
}

/// `Sample` 解码父机（`TAG_WIDTH = u16`），以 `Option<KindParser>` 组合子机。
#[derive(Debug)]
struct SampleParser {
    state_: SampleDecodeState,
    seen_: [bool; SAMPLE_FIELD_COUNT],
    id_: Option<u64>,
    kind_parser_: Option<KindParser>,
    kind_value_: Option<Kind>,
    output_: Option<Sample>,
}

impl SampleParser {
    fn new_() -> Self {
        SampleParser {
            state_: SampleDecodeState::Start,
            seen_: [false; SAMPLE_FIELD_COUNT],
            id_: None,
            kind_parser_: None,
            kind_value_: None,
            output_: None,
        }
    }

    /// 字段值完成后的公共收尾：回到 `NeedFieldOrEnd`。
    fn after_value_(&mut self) -> DecodeAction {
        self.state_ = SampleDecodeState::Fields;
        DecodeAction::NeedFieldOrEnd
    }
}

impl TrMessageDecoder for SampleParser {
    type Output = Sample;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: Self::TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (SampleDecodeState::Start, TokenEvent::StructBegin { count }) => {
                if let Some(count) = count
                    && count != SAMPLE_FIELD_COUNT
                {
                    return Err(TrMessageError::CountMismatch);
                }
                self.state_ = SampleDecodeState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (SampleDecodeState::Fields, TokenEvent::FieldKey(FieldKey::Tag(tag))) => {
                let index = match tag {
                    SAMPLE_ID_TAG => 0usize,
                    SAMPLE_KIND_TAG => 1usize,
                    _ => return Err(TrMessageError::UnknownField),
                };
                if self.seen_[index] {
                    return Err(TrMessageError::DuplicateField);
                }
                self.seen_[index] = true;
                if index == 1usize {
                    // A 风格组合：创建 enum 子机并交回它的首个动作。
                    let child = KindParser::new_();
                    let action = child.start();
                    self.kind_parser_ = Some(child);
                    self.state_ = SampleDecodeState::KindActive;
                    return Ok(action);
                }
                self.state_ = SampleDecodeState::IdValue;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (
                SampleDecodeState::IdValue,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                Ok(self.after_value_())
            }
            (SampleDecodeState::KindActive, event) => {
                // 子机 Done 是内部信号：父机拦截、finish() 取回 Output。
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
            (SampleDecodeState::Fields, TokenEvent::StructEnd) => {
                if !self.seen_.iter().all(|seen| *seen) {
                    return Err(TrMessageError::MissingField);
                }
                let id = self.id_.take().ok_or(TrMessageError::MissingField)?;
                let kind = self
                    .kind_value_
                    .take()
                    .ok_or(TrMessageError::MissingField)?;
                self.output_ = Some(Sample {
                    id_: id,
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

/// 按脚本驱动解码 parser，返回已产生的动作序列与最终结果。
fn drive_decode_(
    events: &[TokenEvent<'static>],
) -> (Vec<DecodeAction>, Result<Sample, TrMessageError>) {
    let mut parser = SampleParser::new_();
    let mut actions = Vec::new();
    for event in events {
        match parser.on_event(*event) {
            Ok(action) => actions.push(action),
            Err(err) => return (actions, Err(err)),
        }
    }
    let output = parser.finish().map_err(|_| TrMessageError::UnexpectedToken);
    (actions, output)
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码：Kind 子机 + Sample 父机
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

/// `Kind` 编码子机（`TAG_WIDTH = u32`）。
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
    const TAG_WIDTH: TagWidth = TagWidth::U32;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            KindEncodeState::Start => EncodeAction::WriteSeqBegin {
                count: KIND_UNION_ARITY,
            },
            KindEncodeState::Tag => match self.value_ {
                Kind::Unit => EncodeAction::WriteVariantTag {
                    tag: KIND_UNIT_TAG,
                    width: Self::TAG_WIDTH,
                    name: KIND_VARIANT_NAMES[0],
                },
                Kind::Num(_) => EncodeAction::WriteVariantTag {
                    tag: KIND_NUM_TAG,
                    width: Self::TAG_WIDTH,
                    name: KIND_VARIANT_NAMES[1],
                },
            },
            KindEncodeState::UnitValue => EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: EncodeValue::Null,
            },
            KindEncodeState::NumValue => match self.value_ {
                Kind::Num(value) => EncodeAction::WriteValue {
                    kind: TokenKind::U64,
                    value: EncodeValue::U64(*value),
                },
                Kind::Unit => unreachable!("NumValue 状态只服务于 Num variant"),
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

/// `Sample` 编码父机状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleEncodeState {
    Start,
    Fields,
    KindActive,
    KindEnd,
    End,
    Done,
}

/// `Sample` 编码父机（`TAG_WIDTH = u16`），`kind` 字段委托 `KindGen`。
struct SampleGen<'v> {
    value_: &'v Sample,
    state_: SampleEncodeState,
    cursor_: usize,
    kind_gen_: Option<KindGen<'v>>,
}

impl<'v> SampleGen<'v> {
    fn new_(value: &'v Sample) -> Self {
        SampleGen {
            value_: value,
            state_: SampleEncodeState::Start,
            cursor_: 0usize,
            kind_gen_: None,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for SampleGen<'v> {
    type Value = Sample;
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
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
                    value: EncodeValue::U64(value.id_),
                },
                1usize => EncodeAction::WriteFieldBegin {
                    field: sample_field_ref_(1usize),
                    key_width,
                },
                _ => {
                    self.state_ = SampleEncodeState::End;
                    EncodeAction::WriteStructEnd
                }
            },
            SampleEncodeState::KindActive => {
                // 委托 enum 子机；子机 Done 时父机发字段收尾。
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
            (SampleEncodeState::Fields, EncodeAck::FieldBegin) => {
                let value: &'v Sample = self.value_;
                self.kind_gen_ = Some(KindGen::new_(&value.kind_));
                self.state_ = SampleEncodeState::KindActive;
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

/// 按动作类型给出驱动用的 ack。
fn ack_for_(action: &EncodeAction<'_>) -> EncodeAck {
    match action {
        EncodeAction::WriteStructBegin { .. } => EncodeAck::StructBegin,
        EncodeAction::WriteStructEnd => EncodeAck::StructEnd,
        EncodeAction::WriteSeqBegin { .. } => EncodeAck::SeqBegin,
        EncodeAction::WriteSeqEnd => EncodeAck::SeqEnd,
        EncodeAction::WriteMapBegin { .. } => EncodeAck::MapBegin,
        EncodeAction::WriteMapEnd => EncodeAck::MapEnd,
        EncodeAction::WriteEntryBegin { .. } => EncodeAck::EntryBegin,
        // 联合 key 与单叶子 key 共用 `EntryBegin` ack。
        EncodeAction::WriteEntryBeginOneOf { .. } => EncodeAck::EntryBegin,
        EncodeAction::WriteEntryEnd => EncodeAck::EntryEnd,
        EncodeAction::WriteEntry { .. } => EncodeAck::Entry,
        EncodeAction::WriteVariantTag { .. } => EncodeAck::VariantTag,
        // enum 级动作（阶段 1 新增原语）：手写协议机也须补齐 ack 映射。
        EncodeAction::WriteEnumHead { .. } => EncodeAck::EnumHead,
        EncodeAction::WriteEnumEnd => EncodeAck::EnumEnd,
        EncodeAction::WriteFieldBegin { .. } => EncodeAck::FieldBegin,
        EncodeAction::WriteFieldEnd => EncodeAck::FieldEnd,
        EncodeAction::WriteField { .. } => EncodeAck::Field,
        EncodeAction::WriteValue { .. } => EncodeAck::Value,
        // generator 侧错误不参与本测试的 ack 序列（手写生成器不会产生）。
        EncodeAction::Fail(_) => unreachable!("手写生成器不应产生 Fail 动作"),
        EncodeAction::Done => unreachable!("Done 不需要 ack"),
    }
}

/// 循环 `next()` → 按动作类型 `ack()`，返回完整动作序列（含末尾 `Done`）。
fn drive_encode_(sample: &Sample) -> Vec<EncodeAction<'_>> {
    let mut generator = SampleGen::new_(sample);
    let mut actions = Vec::new();
    loop {
        let action = generator.next();
        let done = matches!(action, EncodeAction::Done);
        let ack = if done { None } else { Some(ack_for_(&action)) };
        actions.push(action);
        if done {
            return actions;
        }
        if let Some(ack) = ack {
            generator.ack(ack);
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `Sample` 解码动作序列与输出（`Kind::Unit`）。
/// Verify the `Sample` decode action sequence and output for `Kind::Unit`.
///
/// - 目标 / Goal：父机 `start()` 给出 `NeedStructBegin{u16}`；struct 2 字段 +
///   enum union(2) 的每个 token 都产生预期动作，`KindParser` 的 `Done` 被父机
///   拦截，最终输出符合输入。
///   / `start()` yields `NeedStructBegin{u16}`; each token of the two struct fields
///   plus the enum union yields the expected action, the child `Done` is intercepted
///   by the parent, and the output matches the input.
/// - 手段 / Method：按脚本喂 9 个 `TokenEvent`，收集每次 `on_event` 的返回值，
///   最后 `finish()` 取输出。
///   / Feed 9 scripted `TokenEvent`s, collect every returned action, then `finish()`.
/// - 判定 / Criteria：动作序列与写死的期望序列精确相等；输出等于
///   `Sample { id: 7, kind: Unit }`。
///   / The action sequence equals the hard-coded expectation and the output equals
///   `Sample { id: 7, kind: Unit }`.
#[test]
fn decode_unit_sequence_() {
    let events = sample_decode_events_(7u64, Kind::Unit);
    let mut parser = SampleParser::new_();
    assert_eq!(
        parser.start(),
        DecodeAction::NeedStructBegin {
            key_width: TagWidth::U16
        }
    );
    let mut actions = Vec::new();
    for event in &events {
        let action = parser.on_event(*event).expect("Unit 解码不应失败");
        actions.push(action);
    }
    let expected = vec![
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedValue {
            kind: TokenKind::U64,
        },
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedSeqBegin,
        DecodeAction::NeedVariantTag {
            tag_width: TagWidth::U32,
        },
        DecodeAction::NeedValue {
            kind: TokenKind::Unit,
        },
        DecodeAction::NeedSeqEnd,
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::Done,
    ];
    assert_eq!(actions, expected);
    let sample = parser.finish().expect("Unit 协议应已完成");
    assert_eq!(
        sample,
        Sample {
            id_: 7u64,
            kind_: Kind::Unit,
        }
    );
}

/// 验证 `Sample` 解码动作序列与输出（`Kind::Num`）。
/// Verify the `Sample` decode action sequence and output for `Kind::Num`.
///
/// - 目标 / Goal：newtype variant 走 `NeedValue{U64}` 分支，输出携带数值。
///   / The newtype variant takes the `NeedValue{U64}` branch and carries the number.
/// - 手段 / Method：用 `sample_decode_events_(42, Kind::Num(123))` 驱动并收集动作。
///   / Drive with `sample_decode_events_(42, Kind::Num(123))` and collect actions.
/// - 判定 / Criteria：动作序列与期望相等；输出等于 `Sample { id: 42, kind: Num(123) }`。
///   / The sequence matches and the output equals `Sample { id: 42, kind: Num(123) }`.
#[test]
fn decode_num_sequence_() {
    let events = sample_decode_events_(42u64, Kind::Num(123u64));
    let (actions, output) = drive_decode_(&events);
    let expected = vec![
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedValue {
            kind: TokenKind::U64,
        },
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedSeqBegin,
        DecodeAction::NeedVariantTag {
            tag_width: TagWidth::U32,
        },
        DecodeAction::NeedValue {
            kind: TokenKind::U64,
        },
        DecodeAction::NeedSeqEnd,
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::Done,
    ];
    assert_eq!(actions, expected);
    assert_eq!(
        output.expect("Num 解码应成功"),
        Sample {
            id_: 42u64,
            kind_: Kind::Num(123u64),
        }
    );
}

/// 验证未知字段错误：父机在 `FieldKey` 处报 `UnknownField`。
/// Verify the unknown-field error: the parent reports `UnknownField` at `FieldKey`.
///
/// - 目标 / Goal：未知字段 tag 立即失败，且此前动作序列完整。
///   / An unknown field tag fails immediately, after a complete action prefix.
/// - 手段 / Method：先喂 `StructBegin`，再喂未知 tag 的 `FieldKey`。
///   / Feed `StructBegin`, then a `FieldKey` with an unknown tag.
/// - 判定 / Criteria：已产生动作 `[NeedFieldOrEnd]`；错误为 `UnknownField`。
///   / The produced action prefix is `[NeedFieldOrEnd]` and the error is
///   `UnknownField`.
#[test]
fn decode_unknown_field_error_() {
    let events = vec![
        TokenEvent::StructBegin {
            count: Some(SAMPLE_FIELD_COUNT),
        },
        TokenEvent::FieldKey(FieldKey::Tag(0x7fffu32)),
    ];
    let (actions, output) = drive_decode_(&events);
    assert_eq!(actions, vec![DecodeAction::NeedFieldOrEnd]);
    assert_eq!(output, Err(TrMessageError::UnknownField));
}

/// 验证未知 variant 错误：子机报 `UnknownVariant`，父机原样上抛。
/// Verify the unknown-variant error: the child reports `UnknownVariant` and the
/// parent propagates it unchanged.
///
/// - 目标 / Goal：`KindParser` 的 `UnknownVariant` 经过父机转发后仍是同一错误。
///   / `KindParser`'s `UnknownVariant` reaches the caller unchanged via the parent.
/// - 手段 / Method：喂到 `kind` 字段的 union 头后，给出未知 variant tag。
///   / Feed up to the kind union header, then an unknown variant tag.
/// - 判定 / Criteria：已产生动作前缀为三段预期动作；错误为 `UnknownVariant`。
///   / The produced action prefix is the expected three actions and the error is
///   `UnknownVariant`.
#[test]
fn decode_unknown_variant_error_() {
    let events = vec![
        TokenEvent::StructBegin {
            count: Some(SAMPLE_FIELD_COUNT),
        },
        TokenEvent::FieldKey(FieldKey::Tag(SAMPLE_KIND_TAG)),
        TokenEvent::SeqBegin {
            count: Some(KIND_UNION_ARITY),
        },
        TokenEvent::VariantTag(0x7ffeu32),
    ];
    let (actions, output) = drive_decode_(&events);
    let expected = vec![
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedSeqBegin,
        DecodeAction::NeedVariantTag {
            tag_width: TagWidth::U32,
        },
    ];
    assert_eq!(actions, expected);
    assert_eq!(output, Err(TrMessageError::UnknownVariant));
}

/// 验证 `Sample { kind: Unit }` 的编码动作序列。
/// Verify the encode action sequence for `Sample { kind: Unit }`.
///
/// - 目标 / Goal：struct 2 字段 + enum union(2) 的 Unit 分支产生完整 action
///   序列，父机在子机 `Done` 后补 `WriteFieldEnd`。
///   / The two struct fields plus the Unit branch of the enum union produce the
///   full action sequence; the parent emits `WriteFieldEnd` after the child `Done`.
/// - 手段 / Method：循环 `next()`，按动作类型分派 `ack()`，记录全部动作。
///   / Loop `next()`, dispatch `ack()` by action kind, and record every action.
/// - 判定 / Criteria：动作序列与写死的期望序列精确相等。
///   / The action sequence equals the hard-coded expectation.
#[test]
fn encode_unit_sequence_() {
    let sample = Sample {
        id_: 7u64,
        kind_: Kind::Unit,
    };
    let actions = drive_encode_(&sample);
    let expected: Vec<EncodeAction<'_>> = vec![
        EncodeAction::WriteStructBegin {
            count: SAMPLE_FIELD_COUNT,
            key_width: TagWidth::U16,
        },
        EncodeAction::WriteField {
            field: sample_field_ref_(0usize),
            key_width: TagWidth::U16,
            kind: TokenKind::U64,
            value: EncodeValue::U64(7u64),
        },
        EncodeAction::WriteFieldBegin {
            field: sample_field_ref_(1usize),
            key_width: TagWidth::U16,
        },
        EncodeAction::WriteSeqBegin {
            count: KIND_UNION_ARITY,
        },
        EncodeAction::WriteVariantTag {
            tag: KIND_UNIT_TAG,
            width: TagWidth::U32,
            name: KIND_VARIANT_NAMES[0],
        },
        EncodeAction::WriteValue {
            kind: TokenKind::Unit,
            value: EncodeValue::Null,
        },
        EncodeAction::WriteSeqEnd,
        EncodeAction::WriteFieldEnd,
        EncodeAction::WriteStructEnd,
        EncodeAction::Done,
    ];
    assert_eq!(actions, expected);
}

/// 验证 `Sample { kind: Num(123) }` 的编码动作序列。
/// Verify the encode action sequence for `Sample { kind: Num(123) }`.
///
/// - 目标 / Goal：Num newtype 分支写 `WriteValue{U64, 123}`，variant tag/name
///   与 Unit 分支不同。
///   / The Num newtype branch writes `WriteValue{U64, 123}` with its own tag/name.
/// - 手段 / Method：循环 `next()` 并分派 `ack()`，记录全部动作。
///   / Loop `next()`, dispatch `ack()`, and record every action.
/// - 判定 / Criteria：动作序列与期望相等（含 tag/name/数值）。
///   / The action sequence equals the expectation, including tag/name/value.
#[test]
fn encode_num_sequence_() {
    let sample = Sample {
        id_: 42u64,
        kind_: Kind::Num(123u64),
    };
    let actions = drive_encode_(&sample);
    let expected: Vec<EncodeAction<'_>> = vec![
        EncodeAction::WriteStructBegin {
            count: SAMPLE_FIELD_COUNT,
            key_width: TagWidth::U16,
        },
        EncodeAction::WriteField {
            field: sample_field_ref_(0usize),
            key_width: TagWidth::U16,
            kind: TokenKind::U64,
            value: EncodeValue::U64(42u64),
        },
        EncodeAction::WriteFieldBegin {
            field: sample_field_ref_(1usize),
            key_width: TagWidth::U16,
        },
        EncodeAction::WriteSeqBegin {
            count: KIND_UNION_ARITY,
        },
        EncodeAction::WriteVariantTag {
            tag: KIND_NUM_TAG,
            width: TagWidth::U32,
            name: KIND_VARIANT_NAMES[1],
        },
        EncodeAction::WriteValue {
            kind: TokenKind::U64,
            value: EncodeValue::U64(123u64),
        },
        EncodeAction::WriteSeqEnd,
        EncodeAction::WriteFieldEnd,
        EncodeAction::WriteStructEnd,
        EncodeAction::Done,
    ];
    assert_eq!(actions, expected);
}
