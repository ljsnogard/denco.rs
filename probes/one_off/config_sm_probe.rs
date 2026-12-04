//! 配置级探针：只验证复合 parser / generator 在配置变化下的状态与 ack 序列。
//!
//! 不涉及字节层。覆盖：
//! - 全 Optional 结构体的空容器、部分 Some、全 Some；
//! - OptionRepr = Absent / Null 的 encode ack 数量差异；
//! - Order = Fixed / Any；
//! - FieldKey = Name / Tag(u16/u32 FNV) / Index；
//! - 未知字段、重复字段（第一版 Error only）。
//!
//! 编译：rustc --edition 2024 config_sm_probe.rs -o out/config_sm_probe

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 原语与配置
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKey {
    Name(&'static str),
    Tag(u32),
    Index(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    U64,
    String,
    Bytes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    U64(u64),
    String(String),
    Bytes(Vec<u8>),
    Null,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptionRepr {
    Absent,
    Null,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    Fixed,
    Any,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagWidth {
    U16,
    U32,
}

#[derive(Clone, Copy, Debug)]
struct MessageConfig {
    option_repr: OptionRepr,
    order: Order,
    tag_width: TagWidth,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    StructBegin { count: Option<usize> },
    FieldKey(FieldKey),
    Value { kind: Kind, value: Value },
    StructEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeAction {
    NeedStructBegin,
    NeedField,
    NeedValue { field: usize, kind: Kind },
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageError {
    UnexpectedToken,
    MissingField,
    WrongType,
    UnknownField,
    DuplicateField,
    OrderViolation,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// schema
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

const NAMES: [&str; 3usize] = ["a", "b", "c"];
const KINDS: [Kind; 3usize] = [Kind::U64, Kind::String, Kind::Bytes];

#[derive(Clone, Debug, PartialEq, Eq, Default)]
struct MaybeSample {
    a: Option<u64>,
    b: Option<String>,
    c: Option<Vec<u8>>,
}

// FNV-1a 32；MapTag 只支持 u16/u32，按 TagWidth 截断。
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

const TAGS32: [u32; 3usize] = [fnv1a32_(b"a"), fnv1a32_(b"b"), fnv1a32_(b"c")];
const TAGS16: [u16; 3usize] = [
    TAGS32[0] as u16,
    TAGS32[1] as u16,
    TAGS32[2] as u16,
];

// 编译期碰撞检查：同一结构体的字段 tag 在两种宽度下都不能重复。
const _: () = {
    if TAGS16[0] == TAGS16[1] || TAGS16[0] == TAGS16[2] || TAGS16[1] == TAGS16[2] {
        panic!("u16 FNV tag collision");
    }
    if TAGS32[0] == TAGS32[1] || TAGS32[0] == TAGS32[2] || TAGS32[1] == TAGS32[2] {
        panic!("u32 FNV tag collision");
    }
};

fn tag_of_(width: TagWidth, field: usize) -> u32 {
    match width {
        TagWidth::U16 => TAGS16[field] as u32,
        TagWidth::U32 => TAGS32[field],
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：全 Optional 结构体的解码 parser
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParserState {
    Start,
    Fields,
    Value { field: usize },
    Done,
}

#[derive(Debug)]
struct MaybeParser {
    config: MessageConfig,
    state: ParserState,
    seen: [bool; 3usize],
    a: Option<Option<u64>>,
    b: Option<Option<String>>,
    c: Option<Option<Vec<u8>>>,
}

impl MaybeParser {
    fn new_(config: MessageConfig) -> Self {
        MaybeParser {
            config,
            state: ParserState::Start,
            seen: [false; 3usize],
            a: None,
            b: None,
            c: None,
        }
    }

    fn start_(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin
    }

    fn on_event_(&mut self, event: Event) -> Result<DecodeAction, MessageError> {
        match (self.state, event) {
            (ParserState::Start, Event::StructBegin { count: _ }) => {
                self.state = ParserState::Fields;
                Ok(DecodeAction::NeedField)
            }
            (ParserState::Fields, Event::FieldKey(key)) => {
                let Some(field) = self.match_key_(key) else {
                    return Err(MessageError::UnknownField);
                };
                if self.seen[field] {
                    return Err(MessageError::DuplicateField);
                }
                if self.config.order == Order::Fixed {
                    let expected = self
                        .seen
                        .iter()
                        .position(|seen| !seen)
                        .unwrap_or(3usize);
                    if field != expected {
                        return Err(MessageError::OrderViolation);
                    }
                }
                self.state = ParserState::Value { field };
                Ok(DecodeAction::NeedValue {
                    field,
                    kind: KINDS[field],
                })
            }
            (ParserState::Value { field }, Event::Value { kind, value }) => {
                if kind != KINDS[field] {
                    return Err(MessageError::WrongType);
                }
                self.store_(field, value)?;
                self.seen[field] = true;
                self.state = ParserState::Fields;
                Ok(DecodeAction::NeedField)
            }
            (ParserState::Fields, Event::StructEnd) => {
                self.state = ParserState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(MessageError::UnexpectedToken),
        }
    }

    fn match_key_(&self, key: FieldKey) -> Option<usize> {
        match key {
            FieldKey::Name(name) => NAMES.iter().position(|candidate| *candidate == name),
            FieldKey::Tag(tag) => {
                (0usize..3usize).find(|field| tag_of_(self.config.tag_width, *field) == tag)
            }
            FieldKey::Index(index) => (index < 3usize).then_some(index),
        }
    }

    fn store_(&mut self, field: usize, value: Value) -> Result<(), MessageError> {
        match (self.config.option_repr, value) {
            (OptionRepr::Absent, Value::Null) => Err(MessageError::WrongType),
            (_, Value::Null) => {
                match field {
                    0usize => self.a = Some(None),
                    1usize => self.b = Some(None),
                    _ => self.c = Some(None),
                }
                Ok(())
            }
            (_, Value::U64(value)) if field == 0usize => {
                self.a = Some(Some(value));
                Ok(())
            }
            (_, Value::String(value)) if field == 1usize => {
                self.b = Some(Some(value));
                Ok(())
            }
            (_, Value::Bytes(value)) if field == 2usize => {
                self.c = Some(Some(value));
                Ok(())
            }
            _ => Err(MessageError::WrongType),
        }
    }

    fn finish_(self) -> Result<MaybeSample, Self> {
        if self.state != ParserState::Done {
            return Err(self);
        }
        Ok(MaybeSample {
            a: self.a.unwrap_or(None),
            b: self.b.unwrap_or(None),
            c: self.c.unwrap_or(None),
        })
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：全 Optional 结构体的编码 generator
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyKind {
    Name,
    Tag,
    Index,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenState {
    Start,
    Field { cursor: usize },
    End,
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GenValue<'v> {
    U64(u64),
    String(&'v str),
    Bytes(&'v [u8]),
    Null,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GenAction<'v> {
    Begin { count: usize },
    Field {
        key: FieldKey,
        kind: Kind,
        value: GenValue<'v>,
    },
    End,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenAck {
    Begin,
    Field,
    End,
}

struct MaybeGen<'v> {
    value: &'v MaybeSample,
    config: MessageConfig,
    key_kind: KeyKind,
    state: GenState,
    pending: Option<usize>,
}

impl<'v> MaybeGen<'v> {
    fn new_(value: &'v MaybeSample, config: MessageConfig, key_kind: KeyKind) -> Self {
        MaybeGen {
            value,
            config,
            key_kind,
            state: GenState::Start,
            pending: None,
        }
    }

    fn present_(&self, field: usize) -> bool {
        match self.config.option_repr {
            OptionRepr::Absent => match field {
                0usize => self.value.a.is_some(),
                1usize => self.value.b.is_some(),
                _ => self.value.c.is_some(),
            },
            OptionRepr::Null => true,
        }
    }

    fn present_count_(&self) -> usize {
        (0usize..3usize)
            .filter(|field| self.present_(*field))
            .count()
    }

    fn key_for_(&self, field: usize) -> FieldKey {
        match self.key_kind {
            KeyKind::Name => FieldKey::Name(NAMES[field]),
            KeyKind::Tag => FieldKey::Tag(tag_of_(self.config.tag_width, field)),
            KeyKind::Index => FieldKey::Index(field),
        }
    }

    fn next_(&mut self) -> GenAction<'v> {
        match self.state {
            GenState::Start => GenAction::Begin {
                count: self.present_count_(),
            },
            GenState::Field { cursor } => {
                let mut field = cursor;
                while field < 3usize && !self.present_(field) {
                    field += 1usize;
                }
                if field == 3usize {
                    self.state = GenState::End;
                    return GenAction::End;
                }
                self.pending = Some(field);
                let value = match (self.config.option_repr, field, self.value_for_(field)) {
                    (OptionRepr::Null, _, None) => GenValue::Null,
                    (_, 0usize, Some(SomeValue::U64(value))) => GenValue::U64(value),
                    (_, 1usize, Some(SomeValue::String(value))) => GenValue::String(value),
                    (_, 2usize, Some(SomeValue::Bytes(value))) => GenValue::Bytes(value),
                    _ => unreachable!("present 字段必须有值"),
                };
                GenAction::Field {
                    key: self.key_for_(field),
                    kind: KINDS[field],
                    value,
                }
            }
            GenState::End | GenState::Done => GenAction::Done,
        }
    }

    fn value_for_(&self, field: usize) -> Option<SomeValue<'v>> {
        match field {
            0usize => self.value.a.map(SomeValue::U64),
            1usize => self.value.b.as_ref().map(|value| SomeValue::String(value.as_str())),
            _ => self.value.c.as_ref().map(|value| SomeValue::Bytes(value.as_slice())),
        }
    }

    fn ack_(&mut self, ack: GenAck) {
        match (self.state, ack) {
            (GenState::Start, GenAck::Begin) => {
                self.state = GenState::Field { cursor: 0usize };
            }
            (GenState::Field { .. }, GenAck::Field) => {
                let field = self.pending.take().expect("pending 字段");
                self.state = GenState::Field {
                    cursor: field + 1usize,
                };
            }
            (GenState::End, GenAck::End) => {
                self.state = GenState::Done;
            }
            _ => panic!("非法 ack：{:?} / {:?}", self.state, ack),
        }
    }
}

enum SomeValue<'v> {
    U64(u64),
    String(&'v str),
    Bytes(&'v [u8]),
}

fn sample_partial_() -> MaybeSample {
    MaybeSample {
        a: Some(7u64),
        b: None,
        c: Some(vec![1u8, 2u8]),
    }
}

fn main() {
    // 编译期 tag 值
    println!(
        "tags u16 = {:?}, u32 = {:?}",
        TAGS16, TAGS32
    );

    // 1. 空容器 + Absent：parser 从 StructBegin 直接到 StructEnd
    let parser = MaybeParser::new_(MessageConfig {
        option_repr: OptionRepr::Absent,
        order: Order::Any,
        tag_width: TagWidth::U16,
    });
    let mut parser = parser;
    assert_eq!(parser.start_(), DecodeAction::NeedStructBegin);
    assert_eq!(
        parser
            .on_event_(Event::StructBegin { count: Some(0usize) })
            .expect("begin"),
        DecodeAction::NeedField
    );
    assert_eq!(
        parser.on_event_(Event::StructEnd).expect("end"),
        DecodeAction::Done
    );
    assert_eq!(
        parser.finish_().expect("完成"),
        MaybeSample {
            a: None,
            b: None,
            c: None
        }
    );

    // 2. Null：字段显式 null，parser 存 Some(None)
    let mut parser = MaybeParser::new_(MessageConfig {
        option_repr: OptionRepr::Null,
        order: Order::Any,
        tag_width: TagWidth::U16,
    });
    parser
        .on_event_(Event::StructBegin { count: Some(3usize) })
        .expect("begin");
    assert_eq!(
        parser
            .on_event_(Event::FieldKey(FieldKey::Name("a")))
            .expect("key a"),
        DecodeAction::NeedValue {
            field: 0usize,
            kind: Kind::U64
        }
    );
    assert_eq!(
        parser
            .on_event_(Event::Value {
                kind: Kind::U64,
                value: Value::Null,
            })
            .expect("null a"),
        DecodeAction::NeedField
    );
    parser
        .on_event_(Event::FieldKey(FieldKey::Tag(TAGS16[1] as u32)))
        .expect("tag b");
    parser
        .on_event_(Event::Value {
            kind: Kind::String,
            value: Value::Null,
        })
        .expect("null b");
    parser
        .on_event_(Event::FieldKey(FieldKey::Index(2usize)))
        .expect("index c");
    parser
        .on_event_(Event::Value {
            kind: Kind::Bytes,
            value: Value::Null,
        })
        .expect("null c");
    parser.on_event_(Event::StructEnd).expect("end");
    assert_eq!(
        parser.finish_().expect("完成"),
        MaybeSample {
            a: None,
            b: None,
            c: None
        }
    );

    // 3. Any 顺序 + Tag/Index key
    let mut parser = MaybeParser::new_(MessageConfig {
        option_repr: OptionRepr::Absent,
        order: Order::Any,
        tag_width: TagWidth::U16,
    });
    parser
        .on_event_(Event::StructBegin { count: None })
        .expect("begin");
    parser
        .on_event_(Event::FieldKey(FieldKey::Index(2usize)))
        .expect("index c");
    parser
        .on_event_(Event::Value {
            kind: Kind::Bytes,
            value: Value::Bytes(vec![1u8, 2u8]),
        })
        .expect("bytes c");
    parser
        .on_event_(Event::FieldKey(FieldKey::Tag(TAGS16[0] as u32)))
        .expect("tag a");
    parser
        .on_event_(Event::Value {
            kind: Kind::U64,
            value: Value::U64(7u64),
        })
        .expect("u64 a");
    parser.on_event_(Event::StructEnd).expect("end");
    assert_eq!(
        parser.finish_().expect("完成"),
        MaybeSample {
            a: Some(7u64),
            b: None,
            c: Some(vec![1u8, 2u8])
        }
    );

    // 4. Fixed 顺序拒绝乱序
    let mut parser = MaybeParser::new_(MessageConfig {
        option_repr: OptionRepr::Absent,
        order: Order::Fixed,
        tag_width: TagWidth::U32,
    });
    parser
        .on_event_(Event::StructBegin { count: None })
        .expect("begin");
    let err = parser
        .on_event_(Event::FieldKey(FieldKey::Index(1usize)))
        .expect_err("乱序必须失败");
    assert_eq!(err, MessageError::OrderViolation);

    // 5. 未知 / 重复字段
    let mut parser = MaybeParser::new_(MessageConfig {
        option_repr: OptionRepr::Absent,
        order: Order::Any,
        tag_width: TagWidth::U32,
    });
    parser
        .on_event_(Event::StructBegin { count: None })
        .expect("begin");
    let err = parser
        .on_event_(Event::FieldKey(FieldKey::Name("z")))
        .expect_err("未知字段");
    assert_eq!(err, MessageError::UnknownField);

    let mut parser = MaybeParser::new_(MessageConfig {
        option_repr: OptionRepr::Absent,
        order: Order::Any,
        tag_width: TagWidth::U32,
    });
    parser
        .on_event_(Event::StructBegin { count: None })
        .expect("begin");
    parser
        .on_event_(Event::FieldKey(FieldKey::Name("a")))
        .expect("a");
    parser
        .on_event_(Event::Value {
            kind: Kind::U64,
            value: Value::U64(1u64),
        })
        .expect("a value");
    let err = parser
        .on_event_(Event::FieldKey(FieldKey::Name("a")))
        .expect_err("重复字段");
    assert_eq!(err, MessageError::DuplicateField);

    // 6. 编码：Absent / 全 None -> Begin(0) + End，没有字段 ack
    let empty = MaybeSample::default();
    let mut generator = MaybeGen::new_(
        &empty,
        MessageConfig {
            option_repr: OptionRepr::Absent,
            order: Order::Any,
            tag_width: TagWidth::U16,
        },
        KeyKind::Name,
    );
    let mut actions = Vec::new();
    loop {
        match generator.next_() {
            GenAction::Begin { count } => {
                actions.push(format!("begin({count})"));
                generator.ack_(GenAck::Begin);
            }
            GenAction::Field { key, .. } => {
                actions.push(format!("field({key:?})"));
                generator.ack_(GenAck::Field);
            }
            GenAction::End => {
                actions.push("end".to_string());
                generator.ack_(GenAck::End);
            }
            GenAction::Done => break,
        }
    }
    assert_eq!(actions, vec!["begin(0)".to_string(), "end".to_string()]);
    println!("absent empty actions = {:?}", actions);

    // 7. 编码：Null / 全 None -> Begin(3) + 3 个 null + End
    let mut generator = MaybeGen::new_(
        &empty,
        MessageConfig {
            option_repr: OptionRepr::Null,
            order: Order::Any,
            tag_width: TagWidth::U16,
        },
        KeyKind::Tag,
    );
    let mut actions = Vec::new();
    loop {
        match generator.next_() {
            GenAction::Begin { count } => {
                actions.push(format!("begin({count})"));
                generator.ack_(GenAck::Begin);
            }
            GenAction::Field { key, value, .. } => {
                actions.push(format!("field({key:?}, {value:?})"));
                generator.ack_(GenAck::Field);
            }
            GenAction::End => {
                actions.push("end".to_string());
                generator.ack_(GenAck::End);
            }
            GenAction::Done => break,
        }
    }
    assert_eq!(actions.len(), 5usize);
    assert_eq!(actions[0], "begin(3)");
    assert_eq!(actions[4], "end");
    println!("null empty actions = {:?}", actions);

    // 8. 编码：部分 Some + Absent -> count 2，跳过 None 的 b
    let partial = sample_partial_();
    let mut generator = MaybeGen::new_(
        &partial,
        MessageConfig {
            option_repr: OptionRepr::Absent,
            order: Order::Any,
            tag_width: TagWidth::U16,
        },
        KeyKind::Name,
    );
    let mut actions = Vec::new();
    loop {
        match generator.next_() {
            GenAction::Begin { count } => {
                actions.push(format!("begin({count})"));
                generator.ack_(GenAck::Begin);
            }
            GenAction::Field { key, .. } => {
                actions.push(format!("field({key:?})"));
                generator.ack_(GenAck::Field);
            }
            GenAction::End => {
                actions.push("end".to_string());
                generator.ack_(GenAck::End);
            }
            GenAction::Done => break,
        }
    }
    assert_eq!(
        actions,
        vec![
            "begin(2)".to_string(),
            "field(Name(\"a\"))".to_string(),
            "field(Name(\"c\"))".to_string(),
            "end".to_string(),
        ]
    );
    println!("absent partial actions = {:?}", actions);

    println!("config sm probe ok");
}
