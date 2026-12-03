//! 双层状态机的复合层：手写 `MaybeSample` parser / generator。
//!
//! 本文件先只放格式无关的复合层（阶段 B 第一步）；下一步把 JSON token 层和
//! 产品机接到同一组 parser / generator 上。这里不出现任何 JSON 字节、格式
//! codec 或字段类型 → 子 codec 的投影。
//!
//! 覆盖：全 Optional、空容器、Any / Fixed 顺序、未知 / 重复字段、Absent 编码
//! 的 present 扫描与 ack 序列。

use std::alloc::Global;

use abs_str::String;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 语义原语
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    U64,
    String,
    Bytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKey<'k> {
    Name(&'k str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    U64(u64),
    String(String<Global>),
    Bytes(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenEvent<'k> {
    StructBegin { count: Option<usize> },
    FieldKey(FieldKey<'k>),
    Value { kind: TokenKind, value: Value },
    StructEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeAction {
    NeedStructBegin,
    /// 期望 field key 或 StructEnd；空容器也走这里。
    NeedField,
    NeedValue {
        kind: TokenKind,
    },
    Done,
}

/// 编码侧的字段身份；token 层按 layout 选择写 name / tag / 位置值。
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EncodeAction<'v> {
    WriteStructBegin {
        count: usize,
    },
    WriteField {
        field: FieldRef,
        kind: TokenKind,
        value: ValueRef<'v>,
    },
    WriteStructEnd,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeAck {
    StructBegin,
    Field,
    StructEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageError {
    UnexpectedToken,
    WrongType,
    UnknownField,
    DuplicateField,
    OrderViolation,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// schema：全 Optional 的 MaybeSample
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

const FIELD_COUNT: usize = 3usize;
const FIELD_NAMES: [&str; FIELD_COUNT] = ["id", "name", "data"];
const FIELD_KINDS: [TokenKind; FIELD_COUNT] = [TokenKind::U64, TokenKind::String, TokenKind::Bytes];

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

const FIELD_TAGS: [u32; FIELD_COUNT] = [
    fnv1a32_(FIELD_NAMES[0].as_bytes()),
    fnv1a32_(FIELD_NAMES[1].as_bytes()),
    fnv1a32_(FIELD_NAMES[2].as_bytes()),
];

fn field_ref_(field: usize) -> FieldRef {
    FieldRef {
        index: field,
        name: FIELD_NAMES[field],
        tag: FIELD_TAGS[field],
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MaybeSample {
    id: Option<u64>,
    name: Option<String<Global>>,
    data: Option<Vec<u8>>,
}

impl MaybeSample {
    fn empty_() -> Self {
        MaybeSample {
            id: None,
            name: None,
            data: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrderPolicy {
    /// 声明顺序的子序列：允许跳过缺失的 Optional 字段，只拒绝逆序。
    Fixed,
    /// 任意顺序；parser 用 seen 集合。
    Any,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParserConfig {
    order: OrderPolicy,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：解码 parser
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParserState {
    Start,
    Fields,
    Value { field: usize },
    Done,
}

#[derive(Debug)]
struct MaybeDecodeParser {
    config: ParserConfig,
    state: ParserState,
    seen: [bool; FIELD_COUNT],
    last_field: Option<usize>,
    id: Option<u64>,
    name: Option<String<Global>>,
    data: Option<Vec<u8>>,
}

impl MaybeDecodeParser {
    fn new_(config: ParserConfig) -> Self {
        MaybeDecodeParser {
            config,
            state: ParserState::Start,
            seen: [false; FIELD_COUNT],
            last_field: None,
            id: None,
            name: None,
            data: None,
        }
    }

    fn start_(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin
    }

    fn on_event_(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, MessageError> {
        match (self.state, event) {
            (ParserState::Start, TokenEvent::StructBegin { count: _ }) => {
                self.state = ParserState::Fields;
                Ok(DecodeAction::NeedField)
            }
            (ParserState::Fields, TokenEvent::FieldKey(FieldKey::Name(name))) => {
                let Some(field) = FIELD_NAMES.iter().position(|candidate| *candidate == name)
                else {
                    return Err(MessageError::UnknownField);
                };
                if self.seen[field] {
                    return Err(MessageError::DuplicateField);
                }
                if self.config.order == OrderPolicy::Fixed
                    && let Some(last) = self.last_field
                    && field <= last
                {
                    return Err(MessageError::OrderViolation);
                }
                self.last_field = Some(field);
                self.state = ParserState::Value { field };
                Ok(DecodeAction::NeedValue {
                    kind: FIELD_KINDS[field],
                })
            }
            (ParserState::Value { field }, TokenEvent::Value { kind, value }) => {
                if kind != FIELD_KINDS[field] {
                    return Err(MessageError::WrongType);
                }
                match (field, value) {
                    (0usize, Value::U64(value)) => self.id = Some(value),
                    (1usize, Value::String(value)) => self.name = Some(value),
                    (2usize, Value::Bytes(value)) => self.data = Some(value),
                    _ => return Err(MessageError::WrongType),
                }
                self.seen[field] = true;
                self.state = ParserState::Fields;
                Ok(DecodeAction::NeedField)
            }
            (ParserState::Fields, TokenEvent::StructEnd) => {
                self.state = ParserState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(MessageError::UnexpectedToken),
        }
    }

    fn finish_(self) -> Result<MaybeSample, Self> {
        if self.state != ParserState::Done {
            return Err(self);
        }
        Ok(MaybeSample {
            id: self.id,
            name: self.name,
            data: self.data,
        })
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：编码 generator
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenState {
    Start,
    Field { cursor: usize },
    End,
    Done,
}

struct MaybeEncodeGenerator<'v> {
    value: &'v MaybeSample,
    state: GenState,
    pending: Option<usize>,
}

impl<'v> MaybeEncodeGenerator<'v> {
    fn new_(value: &'v MaybeSample) -> Self {
        MaybeEncodeGenerator {
            value,
            state: GenState::Start,
            pending: None,
        }
    }

    fn present_(&self, field: usize) -> bool {
        match field {
            0usize => self.value.id.is_some(),
            1usize => self.value.name.is_some(),
            _ => self.value.data.is_some(),
        }
    }

    fn present_count_(&self) -> usize {
        (0usize..FIELD_COUNT)
            .filter(|field| self.present_(*field))
            .count()
    }

    fn value_for_(&self, field: usize) -> Option<ValueRef<'v>> {
        match field {
            0usize => self.value.id.map(ValueRef::U64),
            1usize => self
                .value
                .name
                .as_ref()
                .map(|value| ValueRef::String(value)),
            _ => self
                .value
                .data
                .as_ref()
                .map(|value| ValueRef::Bytes(value.as_slice())),
        }
    }

    fn next_(&mut self) -> EncodeAction<'v> {
        match self.state {
            GenState::Start => EncodeAction::WriteStructBegin {
                count: self.present_count_(),
            },
            GenState::Field { cursor } => {
                let mut field = cursor;
                while field < FIELD_COUNT && !self.present_(field) {
                    field += 1usize;
                }
                if field == FIELD_COUNT {
                    self.state = GenState::End;
                    return EncodeAction::WriteStructEnd;
                }
                self.pending = Some(field);
                EncodeAction::WriteField {
                    field: field_ref_(field),
                    kind: FIELD_KINDS[field],
                    value: self.value_for_(field).expect("present 字段必须有值"),
                }
            }
            GenState::End | GenState::Done => EncodeAction::Done,
        }
    }

    fn ack_(&mut self, ack: EncodeAck) {
        match (self.state, ack) {
            (GenState::Start, EncodeAck::StructBegin) => {
                self.state = GenState::Field { cursor: 0usize };
            }
            (GenState::Field { .. }, EncodeAck::Field) => {
                let field = self.pending.take().expect("pending 字段");
                self.state = GenState::Field {
                    cursor: field + 1usize,
                };
            }
            (GenState::End, EncodeAck::StructEnd) => {
                self.state = GenState::Done;
            }
            _ => panic!("非法 ack：state={:?} ack={:?}", self.state, ack),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn any_() -> ParserConfig {
    ParserConfig {
        order: OrderPolicy::Any,
    }
}

fn fixed_() -> ParserConfig {
    ParserConfig {
        order: OrderPolicy::Fixed,
    }
}

/// 验证空容器的复合层转移：StructBegin 后直接 StructEnd。
/// Verify an empty container goes directly from StructBegin to StructEnd.
///
/// - 测试目标 / Goal：全 Optional 结构体在没有任何字段事件时也能完成。
///   / A fully optional struct finishes without any field event.
/// - 测试手段 / Method：按 `Start -> StructBegin -> StructEnd` 依次喂 parser。
///   / Feed the parser `Start -> StructBegin -> StructEnd`.
/// - 判定标准 / Criteria：动作是 `NeedField -> Done`，输出三个 `None`。
///   / Actions are `NeedField -> Done`, and the output has three `None`s.
#[test]
fn decode_empty_container_() {
    let mut parser = MaybeDecodeParser::new_(any_());
    assert_eq!(parser.start_(), DecodeAction::NeedStructBegin);
    assert_eq!(
        parser
            .on_event_(TokenEvent::StructBegin {
                count: Some(0usize)
            })
            .expect("begin"),
        DecodeAction::NeedField
    );
    assert_eq!(
        parser.on_event_(TokenEvent::StructEnd).expect("end"),
        DecodeAction::Done
    );
    assert_eq!(parser.finish_().expect("完成"), MaybeSample::empty_());
}

/// 验证任意顺序 + 部分字段的复合层解码。
/// Verify partial fields in any order decode correctly.
///
/// - 测试目标 / Goal：`Any` 下 name、id 以任意顺序出现都能落到正确槽位。
///   / Under `Any`, `name` and `id` land in the right slots in any order.
/// - 测试手段 / Method：先 name 后 id，再 StructEnd。
///   / Feed `name` then `id`, then `StructEnd`.
/// - 判定标准 / Criteria：输出只有 id 与 name 为 Some，data 为 None。
///   / Only `id` and `name` are `Some`; `data` is `None`.
#[test]
fn decode_partial_any_order_() {
    let mut parser = MaybeDecodeParser::new_(any_());
    parser
        .on_event_(TokenEvent::StructBegin { count: None })
        .expect("begin");
    assert_eq!(
        parser
            .on_event_(TokenEvent::FieldKey(FieldKey::Name("name")))
            .expect("name key"),
        DecodeAction::NeedValue {
            kind: TokenKind::String
        }
    );
    parser
        .on_event_(TokenEvent::Value {
            kind: TokenKind::String,
            value: Value::String(String::from("hi")),
        })
        .expect("name value");
    parser
        .on_event_(TokenEvent::FieldKey(FieldKey::Name("id")))
        .expect("id key");
    parser
        .on_event_(TokenEvent::Value {
            kind: TokenKind::U64,
            value: Value::U64(7u64),
        })
        .expect("id value");
    parser.on_event_(TokenEvent::StructEnd).expect("end");

    assert_eq!(
        parser.finish_().expect("完成"),
        MaybeSample {
            id: Some(7u64),
            name: Some(String::from("hi")),
            data: None,
        }
    );
}

/// 验证 bytes 字段落到 data 槽且保留 payload。
/// Verify a bytes field lands in the `data` slot with its payload.
///
/// - 测试目标 / Goal：`Value::Bytes` 的槽位映射与内容不变。
///   / The `Value::Bytes` slot mapping keeps the payload unchanged.
/// - 测试手段 / Method：只喂 `data` 的 FieldKey 与 Bytes 值，再结束。
///   / Feed only `data`'s `FieldKey` and `Bytes` value, then end.
/// - 判定标准 / Criteria：输出只有 data 为 Some，内容等于 `[1,2]`。
///   / Only `data` is `Some`, with content `[1,2]`.
#[test]
fn decode_bytes_field_() {
    let mut parser = MaybeDecodeParser::new_(any_());
    parser
        .on_event_(TokenEvent::StructBegin { count: None })
        .expect("begin");
    parser
        .on_event_(TokenEvent::FieldKey(FieldKey::Name("data")))
        .expect("data key");
    parser
        .on_event_(TokenEvent::Value {
            kind: TokenKind::Bytes,
            value: Value::Bytes(vec![1u8, 2u8]),
        })
        .expect("data value");
    parser.on_event_(TokenEvent::StructEnd).expect("end");
    assert_eq!(
        parser.finish_().expect("完成"),
        MaybeSample {
            id: None,
            name: None,
            data: Some(vec![1u8, 2u8]),
        }
    );
}

/// 验证 Fixed 只拒绝逆序，允许跳过缺失的 Optional 字段。
/// Verify `Fixed` rejects reverse order but allows skipped optional fields.
///
/// - 测试目标 / Goal：Fixed = 声明顺序子序列，不是「下一个未出现下标」。
///   / `Fixed` is a declaration-order subsequence, not "next unseen index".
/// - 测试手段 / Method：先 name（下标 1），再 id（下标 0）。
///   / Feed `name` (index 1), then `id` (index 0).
/// - 判定标准 / Criteria：第二个 FieldKey 返回 `OrderViolation`。
///   / The second `FieldKey` returns `OrderViolation`.
#[test]
fn decode_fixed_rejects_reverse_() {
    let mut parser = MaybeDecodeParser::new_(fixed_());
    parser
        .on_event_(TokenEvent::StructBegin { count: None })
        .expect("begin");
    parser
        .on_event_(TokenEvent::FieldKey(FieldKey::Name("name")))
        .expect("name");
    parser
        .on_event_(TokenEvent::Value {
            kind: TokenKind::String,
            value: Value::String(String::from("hi")),
        })
        .expect("name value");
    let err = parser
        .on_event_(TokenEvent::FieldKey(FieldKey::Name("id")))
        .expect_err("逆序必须失败");
    assert_eq!(err, MessageError::OrderViolation);
}

/// 验证未知字段与重复字段都返回明确的语义错误。
/// Verify unknown and duplicate fields both return explicit semantic errors.
///
/// - 测试目标 / Goal：第一版 `unknown` / `duplicate` 都是 `Error`。
///   / In v1 both `unknown` and `duplicate` are `Error`.
/// - 测试手段 / Method：分别构造未知 key 与重复 id。
///   / Feed an unknown key and a duplicated `id`.
/// - 判定标准 / Criteria：错误分别是 `UnknownField` 与 `DuplicateField`。
///   / Errors are `UnknownField` and `DuplicateField`.
#[test]
fn decode_unknown_and_duplicate_() {
    let mut parser = MaybeDecodeParser::new_(any_());
    parser
        .on_event_(TokenEvent::StructBegin { count: None })
        .expect("begin");
    assert_eq!(
        parser
            .on_event_(TokenEvent::FieldKey(FieldKey::Name("z")))
            .expect_err("未知字段"),
        MessageError::UnknownField
    );

    let mut parser = MaybeDecodeParser::new_(any_());
    parser
        .on_event_(TokenEvent::StructBegin { count: None })
        .expect("begin");
    parser
        .on_event_(TokenEvent::FieldKey(FieldKey::Name("id")))
        .expect("id");
    parser
        .on_event_(TokenEvent::Value {
            kind: TokenKind::U64,
            value: Value::U64(1u64),
        })
        .expect("id value");
    assert_eq!(
        parser
            .on_event_(TokenEvent::FieldKey(FieldKey::Name("id")))
            .expect_err("重复字段"),
        MessageError::DuplicateField
    );
}

/// 验证全 None 时编码只产生 begin(0) + end，没有字段 ack。
/// Verify all-`None` encoding yields only `begin(0)` + `end`, with no field ack.
///
/// - 测试目标 / Goal：Absent 空容器的动作序列与 ack 数量。
///   / Action sequence and ack count for an `Absent` empty container.
/// - 测试手段 / Method：空 `MaybeSample` 驱动 generator 并逐步 ack。
///   / Drive the generator with an empty `MaybeSample`, acking each action.
/// - 判定标准 / Criteria：动作是 `WriteStructBegin{0} -> WriteStructEnd -> Done`。
///   / Actions are `WriteStructBegin{0} -> WriteStructEnd -> Done`.
#[test]
fn encode_all_none_() {
    let sample = MaybeSample::empty_();
    let mut generator = MaybeEncodeGenerator::new_(&sample);

    assert_eq!(
        generator.next_(),
        EncodeAction::WriteStructBegin { count: 0usize }
    );
    generator.ack_(EncodeAck::StructBegin);
    assert_eq!(generator.next_(), EncodeAction::WriteStructEnd);
    generator.ack_(EncodeAck::StructEnd);
    assert_eq!(generator.next_(), EncodeAction::Done);
}

/// 验证部分 Some 时编码只写出 present 字段，并携带正确 FieldRef。
/// Verify partial `Some` encodes only present fields with correct `FieldRef`s.
///
/// - 测试目标 / Goal：present 扫描跳过 None；字段身份 index/name/tag 正确。
///   / Present scan skips `None`; index/name/tag identity is correct.
/// - 测试手段 / Method：`id = Some(7)`、`data = Some([1,2])`、name 缺失。
///   / Set `id = Some(7)`, `data = Some([1,2])`, with `name` absent.
/// - 判定标准 / Criteria：count=2，依次写出 id 与 data，最后 end → Done。
///   / count=2, writes `id` then `data`, then end → Done.
#[test]
fn encode_partial_() {
    let sample = MaybeSample {
        id: Some(7u64),
        name: None,
        data: Some(vec![1u8, 2u8]),
    };
    let mut generator = MaybeEncodeGenerator::new_(&sample);

    assert_eq!(
        generator.next_(),
        EncodeAction::WriteStructBegin { count: 2usize }
    );
    generator.ack_(EncodeAck::StructBegin);
    assert_eq!(
        generator.next_(),
        EncodeAction::WriteField {
            field: FieldRef {
                index: 0usize,
                name: "id",
                tag: FIELD_TAGS[0],
            },
            kind: TokenKind::U64,
            value: ValueRef::U64(7u64),
        }
    );
    generator.ack_(EncodeAck::Field);
    assert_eq!(
        generator.next_(),
        EncodeAction::WriteField {
            field: FieldRef {
                index: 2usize,
                name: "data",
                tag: FIELD_TAGS[2],
            },
            kind: TokenKind::Bytes,
            value: ValueRef::Bytes(&[1u8, 2u8]),
        }
    );
    generator.ack_(EncodeAck::Field);
    assert_eq!(generator.next_(), EncodeAction::WriteStructEnd);
    generator.ack_(EncodeAck::StructEnd);
    assert_eq!(generator.next_(), EncodeAction::Done);
}
