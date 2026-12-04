//! 字节级双层状态机探针：字节/token 层 + 复合 parser/generator + 产品机。
//!
//! 目标：
//! - 验证同一个产品机类型可以同时接真实的 `abs_buff` 同步/异步驱动；
//! - 覆盖 Array/NullPlaceholder、MapName、MapTag(u16/u32)；
//! - 覆盖 count = Exact/Range/Ignore、allow_empty、Fixed/Any、未知/重复 Error；
//! - 1 字节窗口下同步/异步的字节与输出完全一致。
//!
//! 玩具格式（带 count + end tag，简化版）：
//! - `0x01 <count:u8>` struct begin；
//! - `0x02 <len:u8> <name>` 命名字段 key；
//! - `0x07 <tag:u16|u32 BE>` tag 字段 key；
//! - `0x03 <u64 BE>` / `0x04 <len:u8> <utf8>` / `0x05 <len:u8> <bytes>` 值；
//! - `0x08` null（仅 OptionRepr::Null 时）；
//! - `0x06` struct end。
//!
//! 运行：`cargo run --offline`（在 byte_probe 目录）。

use core::{fmt, mem::MaybeUninit, ops::DerefMut, ptr::slice_from_raw_parts_mut};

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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 玩具格式常量
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

const TAG_STRUCT_BEGIN: u8 = 0x01;
const TAG_FIELD_NAME: u8 = 0x02;
const TAG_U64: u8 = 0x03;
const TAG_STR: u8 = 0x04;
const TAG_BYTES: u8 = 0x05;
const TAG_STRUCT_END: u8 = 0x06;
const TAG_FIELD_TAG: u8 = 0x07;
const TAG_NULL: u8 = 0x08;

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
    Tag(u32),
    Index(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    U64(u64),
    String(String),
    Bytes(Vec<u8>),
    Null,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenEvent<'k> {
    StructBegin {
        count: Option<usize>,
    },
    FieldKey(FieldKey<'k>),
    Value {
        kind: TokenKind,
        value: Value,
    },
    StructEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeAction {
    NeedStructBegin,
    NeedField,
    NeedValue { kind: TokenKind },
    /// 本探针里 `NeedField` 已经表示「key 或 StructEnd」，因此不再构造该动作；
    /// 保留以对比两种动作模型。
    #[allow(dead_code)]
    NeedStructEnd,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeAck {
    StructBegin,
    Field,
    StructEnd,
}

/// 编码侧的字段标识：三个 key 形态都由复合层给出，token 层按 layout 选用。
///
/// 设计 note 里 `WriteField { key: FieldKey }` 只带一个 key 变体，无法让 token
/// 层在 Name/Tag/Index 之间切换；探针用 `FieldRef` 显式暴露全部身份，作为候选
/// 修正（见报告中的决策点）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FieldRef {
    index: usize,
    name: &'static str,
    tag: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenValue<'v> {
    U64(u64),
    String(&'v str),
    Bytes(&'v [u8]),
    Null,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EncodeAction<'v> {
    WriteStructBegin { count: usize },
    WriteField {
        field: FieldRef,
        kind: TokenKind,
        value: GenValue<'v>,
    },
    WriteStructEnd,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageError {
    UnexpectedToken,
    /// 全 Optional 探针不会构造；保留以对应设计原语。
    #[allow(dead_code)]
    MissingField,
    WrongType,
    UnknownField,
    DuplicateField,
    OrderViolation,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 配置
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StructLayout {
    Array,
    MapName,
    MapTag,
}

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
}

/// 类型级 tag 宽度：`TAG_BITS` 只允许 16/32，编译期映射到 `TagWidth`。
const fn tag_width_of_bits_(bits: u32) -> TagWidth {
    match bits {
        16u32 => TagWidth::U16,
        32u32 => TagWidth::U32,
        _ => panic!("TagWidth 只支持 16/32"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptionRepr {
    Absent,
    Null,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CountPolicy {
    Exact,
    Range,
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrderPolicy {
    Fixed,
    Any,
}

/// 探针里把格式级/类型级/消息级配置放在一个对象里；正式设计会分层。
///
/// - layout / count / allow_empty：格式级；
/// - option_repr / order：消息级；
/// - tag_width：正式设计是类型级（宏属性），由 parser 的 TAG_WIDTH 与格式匹配。
#[derive(Clone, Copy, Debug)]
struct MessageConfig {
    layout: StructLayout,
    tag_width: TagWidth,
    option_repr: OptionRepr,
    count: CountPolicy,
    allow_empty: bool,
    order: OrderPolicy,
    /// true：容器带 end tag（JSON 风格）；false：只有 count、无 end tag（MP 风格）。
    framed: bool,
}

impl MessageConfig {
    fn map_named_(order: OrderPolicy) -> Self {
        MessageConfig {
            layout: StructLayout::MapName,
            tag_width: TagWidth::U32,
            option_repr: OptionRepr::Absent,
            count: CountPolicy::Range,
            allow_empty: true,
            order,
            framed: true,
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// schema：全 Optional 的 MaybeSample
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

const FIELD_COUNT: usize = 3usize;
const REQUIRED_COUNT: usize = 0usize;
const FIELD_NAMES: [&str; FIELD_COUNT] = ["a", "b", "c"];
const FIELD_KINDS: [TokenKind; FIELD_COUNT] =
    [TokenKind::U64, TokenKind::String, TokenKind::Bytes];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MaybeSample {
    a: Option<u64>,
    b: Option<String>,
    c: Option<Vec<u8>>,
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

const TAG32: [u32; FIELD_COUNT] = [
    fnv1a32_(FIELD_NAMES[0].as_bytes()),
    fnv1a32_(FIELD_NAMES[1].as_bytes()),
    fnv1a32_(FIELD_NAMES[2].as_bytes()),
];
const TAG16: [u32; FIELD_COUNT] = [
    TAG32[0] & 0xffffu32,
    TAG32[1] & 0xffffu32,
    TAG32[2] & 0xffffu32,
];

fn field_tag_(width: TagWidth, field: usize) -> u32 {
    match width {
        TagWidth::U16 => TAG16[field],
        TagWidth::U32 => TAG32[field],
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 错误
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorKind {
    BadTag(u8),
    BadUtf8,
    CountMismatch,
    EmptyNotAllowed,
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

    fn rebase_(mut self, parent_read: usize, parent_sum: usize) -> Self {
        self.sum = parent_sum + self.read;
        self.read += parent_read;
        self
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "probe 错误 {:?}（read={}, sum={}）",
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

impl TrEncodeError for ProbeError {
    fn written(&self) -> usize {
        self.read
    }

    fn sum(&self) -> usize {
        self.sum
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：MaybeSample 的解码 parser（格式无关）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParserState {
    Start,
    Fields,
    Value { field: usize },
    Done,
}

struct MaybeDecodeParser<const TAG_BITS: u32> {
    option_repr: OptionRepr,
    order: OrderPolicy,
    state: ParserState,
    seen: [bool; FIELD_COUNT],
    last_field: Option<usize>,
    a: Option<Option<u64>>,
    b: Option<Option<String>>,
    c: Option<Option<Vec<u8>>>,
}

impl<const TAG_BITS: u32> MaybeDecodeParser<TAG_BITS> {
    fn new_(config: MessageConfig) -> Self {
        MaybeDecodeParser {
            option_repr: config.option_repr,
            order: config.order,
            state: ParserState::Start,
            seen: [false; FIELD_COUNT],
            last_field: None,
            a: None,
            b: None,
            c: None,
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
            (ParserState::Fields, TokenEvent::FieldKey(key)) => {
                let Some(field) = self.match_key_(key) else {
                    return Err(MessageError::UnknownField);
                };
                if self.seen[field] {
                    return Err(MessageError::DuplicateField);
                }
                // Fixed = 声明顺序的子序列：允许跳过 Absent 的 Optional 字段，
                // 但不允许逆序。位置模式下 token 层给出的 Index 天然递增。
                if self.order == OrderPolicy::Fixed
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
                self.store_(field, value)?;
                self.seen[field] = true;
                self.state = ParserState::Fields;
                // 始终回到 NeedField：key-or-end 由 token 层按首字节派发，
                // parser 才能看到重复/逆序 key 并给出语义错误。
                Ok(DecodeAction::NeedField)
            }
            (ParserState::Fields, TokenEvent::StructEnd) => {
                self.state = ParserState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(MessageError::UnexpectedToken),
        }
    }

    fn match_key_(&self, key: FieldKey<'_>) -> Option<usize> {
        match key {
            FieldKey::Name(name) => FIELD_NAMES
                .iter()
                .position(|candidate| *candidate == name),
            FieldKey::Tag(tag) => (0usize..FIELD_COUNT)
                .find(|field| field_tag_(tag_width_of_bits_(TAG_BITS), *field) == tag),
            FieldKey::Index(index) => (index < FIELD_COUNT).then_some(index),
        }
    }

    fn store_(&mut self, field: usize, value: Value) -> Result<(), MessageError> {
        match value {
            Value::Null => {
                if self.option_repr == OptionRepr::Absent {
                    return Err(MessageError::WrongType);
                }
                match field {
                    0usize => self.a = Some(None),
                    1usize => self.b = Some(None),
                    _ => self.c = Some(None),
                }
                Ok(())
            }
            Value::U64(value) if field == 0usize => {
                self.a = Some(Some(value));
                Ok(())
            }
            Value::String(value) if field == 1usize => {
                self.b = Some(Some(value));
                Ok(())
            }
            Value::Bytes(value) if field == 2usize => {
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
// 复合层：MaybeSample 的编码 generator（格式无关）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenState {
    Start,
    Field { cursor: usize },
    End,
    Done,
}

struct MaybeEncodeGenerator<'v, const TAG_BITS: u32> {
    value: &'v MaybeSample,
    option_repr: OptionRepr,
    state: GenState,
    pending: Option<usize>,
}

impl<'v, const TAG_BITS: u32> MaybeEncodeGenerator<'v, TAG_BITS> {
    fn new_(value: &'v MaybeSample, config: MessageConfig) -> Self {
        MaybeEncodeGenerator {
            value,
            option_repr: config.option_repr,
            state: GenState::Start,
            pending: None,
        }
    }

    fn present_(&self, field: usize) -> bool {
        match self.option_repr {
            OptionRepr::Null => true,
            OptionRepr::Absent => match field {
                0usize => self.value.a.is_some(),
                1usize => self.value.b.is_some(),
                _ => self.value.c.is_some(),
            },
        }
    }

    fn present_count_(&self) -> usize {
        (0usize..FIELD_COUNT)
            .filter(|field| self.present_(*field))
            .count()
    }

    fn value_for_(&self, field: usize) -> Option<GenValue<'v>> {
        match field {
            0usize => self.value.a.map(GenValue::U64),
            1usize => self
                .value
                .b
                .as_ref()
                .map(|value| GenValue::String(value.as_str())),
            _ => self
                .value
                .c
                .as_ref()
                .map(|value| GenValue::Bytes(value.as_slice())),
        }
    }

    fn field_ref_(&self, field: usize) -> FieldRef {
        FieldRef {
            index: field,
            name: FIELD_NAMES[field],
            tag: field_tag_(tag_width_of_bits_(TAG_BITS), field),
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
                let value = match (self.option_repr, self.value_for_(field)) {
                    (OptionRepr::Null, None) => GenValue::Null,
                    (_, Some(value)) => value,
                    (OptionRepr::Absent, None) => unreachable!("Absent 的 None 字段不会 present"),
                };
                EncodeAction::WriteField {
                    field: self.field_ref_(field),
                    kind: FIELD_KINDS[field],
                    value,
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
// 两层之间的 trait（探针私有；正式名字待定）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

trait ProbeDecodeParser {
    type Output;
    const FIELD_COUNT: usize;
    const REQUIRED_COUNT: usize;
    /// 类型级 tag 宽度；格式 token 层从这里取 wire 宽度。
    const TAG_WIDTH: TagWidth;

    fn start_(&self) -> DecodeAction;

    fn on_event_(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, MessageError>;

    fn finish_(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}

trait ProbeEncodeGenerator<'v> {
    /// 类型级 tag 宽度；编码 writer 从这里取 wire 宽度。
    const TAG_WIDTH: TagWidth;

    fn next_(&mut self) -> EncodeAction<'v>;

    fn ack_(&mut self, ack: EncodeAck);
}

impl<const TAG_BITS: u32> ProbeDecodeParser for MaybeDecodeParser<TAG_BITS> {
    type Output = MaybeSample;
    const FIELD_COUNT: usize = FIELD_COUNT;
    const REQUIRED_COUNT: usize = REQUIRED_COUNT;
    const TAG_WIDTH: TagWidth = tag_width_of_bits_(TAG_BITS);

    fn start_(&self) -> DecodeAction {
        MaybeDecodeParser::start_(self)
    }

    fn on_event_(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, MessageError> {
        MaybeDecodeParser::on_event_(self, event)
    }

    fn finish_(self) -> Result<Self::Output, Self> {
        MaybeDecodeParser::finish_(self)
    }
}

impl<'v, const TAG_BITS: u32> ProbeEncodeGenerator<'v>
    for MaybeEncodeGenerator<'v, TAG_BITS>
{
    const TAG_WIDTH: TagWidth = tag_width_of_bits_(TAG_BITS);

    fn next_(&mut self) -> EncodeAction<'v> {
        MaybeEncodeGenerator::next_(self)
    }

    fn ack_(&mut self, ack: EncodeAck) {
        MaybeEncodeGenerator::ack_(self, ack)
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 字节/token 层：解码 token
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenValue {
    StructBegin { count: usize },
    StructEnd,
    FieldName(String),
    FieldTag(u32),
    FieldIndex(usize),
    U64(u64),
    Str(String),
    Bytes(Vec<u8>),
    Null,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenStatus {
    Progress { read: usize, needed: usize },
    Done { read: usize, value: TokenValue },
}

struct StructBeginDec {
    tag_done: bool,
}

impl StructBeginDec {
    fn new_() -> Self {
        StructBeginDec { tag_done: false }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TokenStatus, ProbeError> {
        let mut read = 0usize;
        if !self.tag_done {
            let Some(&tag) = rx.first() else {
                return Ok(TokenStatus::Progress { read: 0, needed: 1usize });
            };
            if tag != TAG_STRUCT_BEGIN {
                return Err(ProbeError::new_(ErrorKind::BadTag(tag), 0usize, 0usize));
            }
            self.tag_done = true;
            read = 1usize;
        }
        let Some(&count) = rx.get(read) else {
            return Ok(TokenStatus::Progress {
                read,
                needed: 1usize,
            });
        };
        Ok(TokenStatus::Done {
            read: read + 1usize,
            value: TokenValue::StructBegin {
                count: count as usize,
            },
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKeyStage {
    Tag,
    NameLen,
    NameBody,
    TagBody,
}

/// 读取 `NeedField` 对应的 token：字段 key **或** StructEnd。
///
/// `DecodeAction::NeedField` 的语义是「key 或 StructEnd」，因此 token 层必须
/// 按首字节派发，不能只按 layout 固定读 name/tag；空 map 就是这条路径。
struct FieldKeyDec {
    layout: StructLayout,
    width: TagWidth,
    stage: FieldKeyStage,
    name_len: usize,
    tag_buf: [u8; 4usize],
    tag_pos: usize,
    name: Vec<u8>,
}

impl FieldKeyDec {
    fn new_(layout: StructLayout, width: TagWidth) -> Self {
        FieldKeyDec {
            layout,
            width,
            stage: FieldKeyStage::Tag,
            name_len: 0usize,
            tag_buf: [0u8; 4usize],
            tag_pos: 0usize,
            name: Vec::new(),
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TokenStatus, ProbeError> {
        let mut read = 0usize;
        loop {
            match self.stage {
                FieldKeyStage::Tag => {
                    let Some(&tag) = rx.get(read) else {
                        return Ok(TokenStatus::Progress {
                            read,
                            needed: 1usize,
                        });
                    };
                    read += 1usize;
                    match tag {
                        TAG_STRUCT_END => {
                            return Ok(TokenStatus::Done {
                                read,
                                value: TokenValue::StructEnd,
                            });
                        }
                        TAG_FIELD_NAME if self.layout == StructLayout::MapName => {
                            self.stage = FieldKeyStage::NameLen;
                        }
                        TAG_FIELD_TAG if self.layout == StructLayout::MapTag => {
                            self.stage = FieldKeyStage::TagBody;
                        }
                        _ => {
                            return Err(ProbeError::new_(ErrorKind::BadTag(tag), 0usize, 0usize));
                        }
                    }
                }
                FieldKeyStage::NameLen => {
                    let Some(&len) = rx.get(read) else {
                        return Ok(TokenStatus::Progress {
                            read,
                            needed: 1usize,
                        });
                    };
                    self.name_len = len as usize;
                    read += 1usize;
                    self.stage = FieldKeyStage::NameBody;
                }
                FieldKeyStage::NameBody => {
                    while read < rx.len() && self.name.len() < self.name_len {
                        self.name.push(rx[read]);
                        read += 1usize;
                    }
                    if self.name.len() < self.name_len {
                        return Ok(TokenStatus::Progress {
                            read,
                            needed: self.name_len - self.name.len(),
                        });
                    }
                    let bytes = core::mem::take(&mut self.name);
                    let name = String::from_utf8(bytes)
                        .map_err(|_| ProbeError::new_(ErrorKind::BadUtf8, read, 0usize))?;
                    return Ok(TokenStatus::Done {
                        read,
                        value: TokenValue::FieldName(name),
                    });
                }
                FieldKeyStage::TagBody => {
                    let width = self.width.bytes_();
                    while read < rx.len() && self.tag_pos < width {
                        self.tag_buf[self.tag_pos] = rx[read];
                        self.tag_pos += 1usize;
                        read += 1usize;
                    }
                    if self.tag_pos < width {
                        return Ok(TokenStatus::Progress {
                            read,
                            needed: width - self.tag_pos,
                        });
                    }
                    let tag = match self.width {
                        TagWidth::U16 => {
                            u16::from_be_bytes([self.tag_buf[0], self.tag_buf[1]]) as u32
                        }
                        TagWidth::U32 => u32::from_be_bytes(self.tag_buf),
                    };
                    return Ok(TokenStatus::Done {
                        read,
                        value: TokenValue::FieldTag(tag),
                    });
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScalarKind {
    U64,
    Str,
    Bytes,
}

struct ScalarDec {
    kind: ScalarKind,
    allow_null: bool,
    tag_done: bool,
    len: Option<usize>,
    buf: Vec<u8>,
}

impl ScalarDec {
    fn new_(kind: ScalarKind, allow_null: bool) -> Self {
        ScalarDec {
            kind,
            allow_null,
            tag_done: false,
            len: None,
            buf: Vec::new(),
        }
    }

    fn expected_tag_(&self) -> u8 {
        match self.kind {
            ScalarKind::U64 => TAG_U64,
            ScalarKind::Str => TAG_STR,
            ScalarKind::Bytes => TAG_BYTES,
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TokenStatus, ProbeError> {
        let mut read = 0usize;
        if !self.tag_done {
            let Some(&tag) = rx.first() else {
                return Ok(TokenStatus::Progress { read: 0, needed: 1usize });
            };
            if self.allow_null && tag == TAG_NULL {
                return Ok(TokenStatus::Done {
                    read: 1usize,
                    value: TokenValue::Null,
                });
            }
            if tag != self.expected_tag_() {
                return Err(ProbeError::new_(ErrorKind::BadTag(tag), 0usize, 0usize));
            }
            self.tag_done = true;
            read = 1usize;
        }

        if self.kind == ScalarKind::U64 {
            while read < rx.len() && self.buf.len() < 8usize {
                self.buf.push(rx[read]);
                read += 1usize;
            }
            if self.buf.len() == 8usize {
                let mut bytes = [0u8; 8usize];
                bytes.copy_from_slice(&self.buf);
                return Ok(TokenStatus::Done {
                    read,
                    value: TokenValue::U64(u64::from_be_bytes(bytes)),
                });
            }
            return Ok(TokenStatus::Progress {
                read,
                needed: 8usize - self.buf.len(),
            });
        }

        if self.len.is_none() {
            let Some(&len) = rx.get(read) else {
                return Ok(TokenStatus::Progress {
                    read,
                    needed: 1usize,
                });
            };
            self.len = Some(len as usize);
            read += 1usize;
        }
        let len = self.len.expect("len 已读取");
        while read < rx.len() && self.buf.len() < len {
            self.buf.push(rx[read]);
            read += 1usize;
        }
        if self.buf.len() < len {
            return Ok(TokenStatus::Progress {
                read,
                needed: len - self.buf.len(),
            });
        }
        let bytes = core::mem::take(&mut self.buf);
        let value = match self.kind {
            ScalarKind::Str => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| ProbeError::new_(ErrorKind::BadUtf8, read, 0usize))?;
                TokenValue::Str(text)
            }
            ScalarKind::Bytes => TokenValue::Bytes(bytes),
            ScalarKind::U64 => unreachable!(),
        };
        Ok(TokenStatus::Done { read, value })
    }
}

struct StructEndDec {
    tag_done: bool,
}

impl StructEndDec {
    fn new_() -> Self {
        StructEndDec { tag_done: false }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TokenStatus, ProbeError> {
        let Some(&tag) = rx.first() else {
            return Ok(TokenStatus::Progress { read: 0, needed: 1usize });
        };
        if tag != TAG_STRUCT_END {
            return Err(ProbeError::new_(ErrorKind::BadTag(tag), 0usize, 0usize));
        }
        self.tag_done = true;
        Ok(TokenStatus::Done {
            read: 1usize,
            value: TokenValue::StructEnd,
        })
    }
}

enum ToyTokenDecoder {
    StructBegin(StructBeginDec),
    FieldKey(FieldKeyDec),
    Scalar(ScalarDec),
    StructEnd(StructEndDec),
}

impl ToyTokenDecoder {
    fn feed_(&mut self, rx: &[u8]) -> Result<TokenStatus, ProbeError> {
        match self {
            ToyTokenDecoder::StructBegin(decoder) => decoder.feed_(rx),
            ToyTokenDecoder::FieldKey(decoder) => decoder.feed_(rx),
            ToyTokenDecoder::Scalar(decoder) => decoder.feed_(rx),
            ToyTokenDecoder::StructEnd(decoder) => decoder.feed_(rx),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 字节/token 层：编码 token（流式写出，不整段缓冲）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeTokenStatus {
    Progress { written: usize, needed: usize },
    Done { written: usize },
}

enum WriterKind<'v> {
    StructBegin { count: usize },
    Field {
        key: Option<FieldKey<'static>>,
        tag_width: TagWidth,
        value: GenValue<'v>,
    },
    StructEnd { framed: bool },
}

struct ToyTokenWriter<'v> {
    kind: WriterKind<'v>,
    pos: usize,
}

fn key_len_for_(key: Option<FieldKey<'_>>, width: TagWidth) -> usize {
    match key {
        None => 0usize,
        Some(FieldKey::Name(name)) => 2usize + name.len(),
        Some(FieldKey::Tag(_)) => 1usize + width.bytes_(),
        Some(FieldKey::Index(_)) => 0usize,
    }
}

fn key_byte_at_(key: FieldKey<'_>, width: TagWidth, index: usize) -> u8 {
    match key {
        FieldKey::Name(name) => match index {
            0usize => TAG_FIELD_NAME,
            1usize => name.len() as u8,
            _ => name.as_bytes()[index - 2usize],
        },
        FieldKey::Tag(tag) => {
            if index == 0usize {
                return TAG_FIELD_TAG;
            }
            match width {
                TagWidth::U16 => (tag as u16).to_be_bytes()[index - 1usize],
                TagWidth::U32 => tag.to_be_bytes()[index - 1usize],
            }
        }
        FieldKey::Index(_) => unreachable!("位置模式不写 key"),
    }
}

fn value_len_(value: GenValue<'_>) -> usize {
    match value {
        GenValue::U64(_) => 9usize,
        GenValue::String(text) => 2usize + text.len(),
        GenValue::Bytes(bytes) => 2usize + bytes.len(),
        GenValue::Null => 1usize,
    }
}

fn value_byte_at_(value: GenValue<'_>, index: usize) -> u8 {
    match value {
        GenValue::U64(value) => {
            if index == 0usize {
                TAG_U64
            } else {
                value.to_be_bytes()[index - 1usize]
            }
        }
        GenValue::String(text) => match index {
            0usize => TAG_STR,
            1usize => text.len() as u8,
            _ => text.as_bytes()[index - 2usize],
        },
        GenValue::Bytes(bytes) => match index {
            0usize => TAG_BYTES,
            1usize => bytes.len() as u8,
            _ => bytes[index - 2usize],
        },
        GenValue::Null => TAG_NULL,
    }
}

impl<'v> ToyTokenWriter<'v> {
    fn total_len_(&self) -> usize {
        match &self.kind {
            WriterKind::StructBegin { .. } => 2usize,
            WriterKind::Field {
                key,
                tag_width,
                value,
            } => key_len_for_(*key, *tag_width) + value_len_(*value),
            WriterKind::StructEnd { framed } => usize::from(*framed),
        }
    }

    fn byte_at_(&self, index: usize) -> u8 {
        match &self.kind {
            WriterKind::StructBegin { count } => {
                if index == 0usize {
                    TAG_STRUCT_BEGIN
                } else {
                    *count as u8
                }
            }
            WriterKind::Field {
                key,
                tag_width,
                value,
            } => {
                let key_len = key_len_for_(*key, *tag_width);
                if index < key_len {
                    key_byte_at_(key.expect("key 存在"), *tag_width, index)
                } else {
                    value_byte_at_(*value, index - key_len)
                }
            }
            WriterKind::StructEnd { .. } => TAG_STRUCT_END,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, ProbeError> {
        let total = self.total_len_();
        let mut written = 0usize;
        while written < tx.len() && self.pos < total {
            tx[written] = self.byte_at_(self.pos);
            written += 1usize;
            self.pos += 1usize;
        }
        if self.pos == total {
            Ok(EncodeTokenStatus::Done { written })
        } else {
            Ok(EncodeTokenStatus::Progress {
                written,
                needed: total - self.pos,
            })
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 产品机：解码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    StructBegin,
    FieldKey,
    Value { kind: TokenKind },
    StructEnd,
    Done,
}

fn step_from_action_(action: DecodeAction) -> Step {
    match action {
        DecodeAction::NeedStructBegin => Step::StructBegin,
        DecodeAction::NeedField => Step::FieldKey,
        DecodeAction::NeedValue { kind } => Step::Value { kind },
        DecodeAction::NeedStructEnd => Step::StructEnd,
        DecodeAction::Done => Step::Done,
    }
}

struct ToyDecodeState {
    step: Step,
    active: Option<ToyTokenDecoder>,
    total: usize,
    entries: usize,
    declared_count: Option<usize>,
}

struct ToyDecodeMachine<'a, P> {
    parser: &'a mut P,
    state: &'a mut ToyDecodeState,
    config: MessageConfig,
}

impl<P> ToyDecodeMachine<'_, P>
where
    P: ProbeDecodeParser,
{
    fn make_token_(&self) -> ToyTokenDecoder {
        match self.state.step {
            Step::StructBegin => ToyTokenDecoder::StructBegin(StructBeginDec::new_()),
            Step::FieldKey => {
                ToyTokenDecoder::FieldKey(FieldKeyDec::new_(self.config.layout, P::TAG_WIDTH))
            }
            Step::Value { kind } => {
                let allow_null = self.config.option_repr == OptionRepr::Null;
                let scalar = match kind {
                    TokenKind::U64 => ScalarKind::U64,
                    TokenKind::String => ScalarKind::Str,
                    TokenKind::Bytes => ScalarKind::Bytes,
                };
                ToyTokenDecoder::Scalar(ScalarDec::new_(scalar, allow_null))
            }
            Step::StructEnd => ToyTokenDecoder::StructEnd(StructEndDec::new_()),
            Step::Done => unreachable!("Done 不创建 token"),
        }
    }

    fn validate_count_(&self, count: usize) -> Result<(), ErrorKind> {
        match self.config.count {
            CountPolicy::Ignore => Ok(()),
            CountPolicy::Exact => {
                if count == P::FIELD_COUNT {
                    Ok(())
                } else {
                    Err(ErrorKind::CountMismatch)
                }
            }
            CountPolicy::Range => {
                if count < P::REQUIRED_COUNT || count > P::FIELD_COUNT {
                    Err(ErrorKind::CountMismatch)
                } else {
                    Ok(())
                }
            }
        }
    }

    /// `allow_empty` 在容器真正结束时按实际 entry 数检查，而不是 header count。
    fn check_end_(&self, read: usize) -> Result<(), ProbeError> {
        if self.state.entries == 0usize && !self.config.allow_empty {
            return Err(ProbeError::new_(
                ErrorKind::EmptyNotAllowed,
                read,
                self.state.total + read,
            ));
        }
        Ok(())
    }

    fn advance_(&mut self, event: TokenEvent<'_>, read: usize) -> Result<(), ProbeError> {
        match self.parser.on_event_(event) {
            Ok(action) => {
                self.state.step = step_from_action_(action);
                Ok(())
            }
            Err(err) => Err(ProbeError::new_(
                ErrorKind::Message(err),
                read,
                self.state.total + read,
            )),
        }
    }

    fn on_token_(&mut self, value: TokenValue, read: usize) -> Result<(), ProbeError> {
        match self.state.step {
            Step::StructBegin => {
                let TokenValue::StructBegin { count } = value else {
                    return Err(ProbeError::new_(
                        ErrorKind::Message(MessageError::UnexpectedToken),
                        read,
                        self.state.total + read,
                    ));
                };
                // 这里的 `read` 已经是本次 feed 的消费量（count 字节可能是在
                // 上一个窗口读完的），不能再 rebase 一次。
                if let Err(kind) = self.validate_count_(count) {
                    return Err(ProbeError::new_(kind, read, self.state.total + read));
                }
                self.state.declared_count = Some(count);
                self.advance_(TokenEvent::StructBegin { count: Some(count) }, read)
            }
            Step::FieldKey => {
                // `name` 的借用必须活到 `advance_` 调用结束；事件本身不会跨 feed 保存。
                if !matches!(value, TokenValue::StructEnd) {
                    self.state.entries += 1usize;
                }
                match value {
                    TokenValue::FieldName(name) => self.advance_(
                        TokenEvent::FieldKey(FieldKey::Name(name.as_str())),
                        read,
                    ),
                    TokenValue::FieldTag(tag) => {
                        self.advance_(TokenEvent::FieldKey(FieldKey::Tag(tag)), read)
                    }
                    TokenValue::FieldIndex(index) => {
                        self.advance_(TokenEvent::FieldKey(FieldKey::Index(index)), read)
                    }
                    // `NeedField` 也接受 StructEnd（空 map / 字段已全部结束）。
                    TokenValue::StructEnd => {
                        self.check_end_(read)?;
                        self.advance_(TokenEvent::StructEnd, read)
                    }
                    _ => Err(ProbeError::new_(
                        ErrorKind::Message(MessageError::UnexpectedToken),
                        read,
                        self.state.total + read,
                    )),
                }
            }
            Step::Value { kind } => {
                let event = match value {
                    TokenValue::U64(value) => TokenEvent::Value {
                        kind: TokenKind::U64,
                        value: Value::U64(value),
                    },
                    TokenValue::Str(text) => TokenEvent::Value {
                        kind: TokenKind::String,
                        value: Value::String(text),
                    },
                    TokenValue::Bytes(bytes) => TokenEvent::Value {
                        kind: TokenKind::Bytes,
                        value: Value::Bytes(bytes),
                    },
                    TokenValue::Null => TokenEvent::Value {
                        kind,
                        value: Value::Null,
                    },
                    _ => {
                        return Err(ProbeError::new_(
                            ErrorKind::Message(MessageError::UnexpectedToken),
                            read,
                            self.state.total + read,
                        ));
                    }
                };
                self.advance_(event, read)
            }
            Step::StructEnd => {
                let TokenValue::StructEnd = value else {
                    return Err(ProbeError::new_(
                        ErrorKind::Message(MessageError::UnexpectedToken),
                        read,
                        self.state.total + read,
                    ));
                };
                self.check_end_(read)?;
                self.advance_(TokenEvent::StructEnd, read)
            }
            Step::Done => Err(ProbeError::new_(
                ErrorKind::Message(MessageError::UnexpectedToken),
                read,
                self.state.total + read,
            )),
        }
    }
}

impl<P> TrDecodeMachine for ToyDecodeMachine<'_, P>
where
    P: ProbeDecodeParser,
{
    type Error = ProbeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        loop {
            if self.state.active.is_some() {
                let status = self
                    .state
                    .active
                    .as_mut()
                    .expect("active 存在")
                    .feed_(&rx[read..]);
                match status {
                    Ok(TokenStatus::Progress {
                        read: token_read,
                        needed,
                    }) => {
                        read += token_read;
                        self.state.total += read;
                        return Ok(DecodeMachineStatus::Progress { read, needed });
                    }
                    Ok(TokenStatus::Done {
                        read: token_read,
                        value,
                    }) => {
                        read += token_read;
                        self.state.active = None;
                        self.on_token_(value, read)?;
                    }
                    Err(err) => {
                        return Err(err.rebase_(read, self.state.total + read));
                    }
                }
            } else if self.state.step == Step::Done {
                self.state.total += read;
                return Ok(DecodeMachineStatus::Success {
                    read,
                    sum: self.state.total,
                });
            } else if self.state.step == Step::FieldKey
                && !self.config.framed
                && self.state.entries >= self.state.declared_count.unwrap_or(0usize)
            {
                // MP 风格：count 就是容器长度，没有 end tag；entry 用完后由
                // token 层合成 StructEnd 事件。
                self.on_token_(TokenValue::StructEnd, read)?;
            } else if self.config.layout == StructLayout::Array
                && self.state.step == Step::FieldKey
            {
                // 位置布局的槽位数由 count 决定（NullPlaceholder 下等于字段数）。
                // framed 时槽位用完后转去读 end tag；unframed 时上面已合成结束。
                let slots = self.state.declared_count.unwrap_or(P::FIELD_COUNT);
                if self.state.entries < slots {
                    let index = self.state.entries;
                    // entries 统一在 `on_token_` 的 FieldKey 分支递增。
                    self.on_token_(TokenValue::FieldIndex(index), read)?;
                } else {
                    self.state.step = Step::StructEnd;
                }
            } else {
                self.state.active = Some(self.make_token_());
            }
        }
    }
}

struct MaybeSampleDecoder<const TAG_BITS: u32> {
    parser: MaybeDecodeParser<TAG_BITS>,
    state: ToyDecodeState,
    config: MessageConfig,
}

impl<const TAG_BITS: u32> MaybeSampleDecoder<TAG_BITS> {
    fn new_(config: MessageConfig) -> Self {
        assert!(
            config.layout != StructLayout::Array || config.option_repr == OptionRepr::Null,
            "Array 布局必须配 NullPlaceholder（探针不含 HolePolicy）"
        );
        let parser = MaybeDecodeParser::<TAG_BITS>::new_(config);
        let step = step_from_action_(ProbeDecodeParser::start_(&parser));
        MaybeSampleDecoder {
            parser,
            state: ToyDecodeState {
                step,
                active: None,
                total: 0usize,
                entries: 0usize,
                declared_count: None,
            },
            config,
        }
    }
}

impl<const TAG_BITS: u32> TrDecoder<MaybeSample> for MaybeSampleDecoder<TAG_BITS> {
    type Error = ProbeError;
    type Machine<'a> = ToyDecodeMachine<'a, MaybeDecodeParser<TAG_BITS>>;
    type Output = MaybeSample;

    fn machine(&mut self) -> Self::Machine<'_> {
        ToyDecodeMachine {
            parser: &mut self.parser,
            state: &mut self.state,
            config: self.config,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state.step != Step::Done {
            return Err(self);
        }
        let MaybeSampleDecoder {
            parser,
            state,
            config,
        } = self;
        match ProbeDecodeParser::finish_(parser) {
            Ok(sample) => Ok(sample),
            Err(parser) => Err(MaybeSampleDecoder::<TAG_BITS> {
                parser,
                state,
                config,
            }),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 产品机：编码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct ToyEncodeState<'v> {
    active: Option<(ToyTokenWriter<'v>, EncodeAck)>,
    total: usize,
}

struct ToyEncodeMachine<'a, 'v, G> {
    generator: &'a mut G,
    state: &'a mut ToyEncodeState<'v>,
    config: MessageConfig,
}

fn make_writer_<'v, G>(
    action: EncodeAction<'v>,
    config: MessageConfig,
) -> (ToyTokenWriter<'v>, EncodeAck)
where
    G: ProbeEncodeGenerator<'v>,
{
    match action {
        EncodeAction::WriteStructBegin { count } => (
            ToyTokenWriter {
                kind: WriterKind::StructBegin { count },
                pos: 0usize,
            },
            EncodeAck::StructBegin,
        ),
        EncodeAction::WriteField {
            field,
            kind: _,
            value,
        } => {
            if let GenValue::String(text) = value {
                assert!(text.len() <= u8::MAX as usize, "探针长度必须 < 256");
            }
            if let GenValue::Bytes(bytes) = value {
                assert!(bytes.len() <= u8::MAX as usize, "探针长度必须 < 256");
            }
            let key = match config.layout {
                StructLayout::Array => None,
                StructLayout::MapName => Some(FieldKey::Name(field.name)),
                StructLayout::MapTag => Some(FieldKey::Tag(field.tag)),
            };
            (
                ToyTokenWriter {
                    kind: WriterKind::Field {
                        key,
                        tag_width: G::TAG_WIDTH,
                        value,
                    },
                    pos: 0usize,
                },
                EncodeAck::Field,
            )
        }
        EncodeAction::WriteStructEnd => (
            ToyTokenWriter {
                kind: WriterKind::StructEnd {
                    framed: config.framed,
                },
                pos: 0usize,
            },
            EncodeAck::StructEnd,
        ),
        EncodeAction::Done => unreachable!("Done 不创建 writer"),
    }
}

impl<'v, G> TrEncodeMachine for ToyEncodeMachine<'_, 'v, G>
where
    G: ProbeEncodeGenerator<'v>,
{
    type Error = ProbeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let mut written = 0usize;
        loop {
            if self.state.active.is_some() {
                let status = self
                    .state
                    .active
                    .as_mut()
                    .expect("active 存在")
                    .0
                    .feed_(&mut tx[written..]);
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
                        return Err(err.rebase_(written, self.state.total + written));
                    }
                }
            } else {
                match self.generator.next_() {
                    EncodeAction::Done => {
                        self.state.total += written;
                        return Ok(EncodeMachineStatus::Success {
                            written,
                            sum: self.state.total,
                        });
                    }
                    action => {
                        let (writer, ack) = make_writer_::<G>(action, self.config);
                        self.state.active = Some((writer, ack));
                    }
                }
            }
        }
    }
}

struct MaybeSampleEncoder<'v, const TAG_BITS: u32> {
    generator: MaybeEncodeGenerator<'v, TAG_BITS>,
    state: ToyEncodeState<'v>,
    config: MessageConfig,
}

impl<'v, const TAG_BITS: u32> MaybeSampleEncoder<'v, TAG_BITS> {
    fn new_(value: &'v MaybeSample, config: MessageConfig) -> Self {
        assert!(
            config.layout != StructLayout::Array || config.option_repr == OptionRepr::Null,
            "Array 布局必须配 NullPlaceholder（探针不含 HolePolicy）"
        );
        MaybeSampleEncoder {
            generator: MaybeEncodeGenerator::<TAG_BITS>::new_(value, config),
            state: ToyEncodeState {
                active: None,
                total: 0usize,
            },
            config,
        }
    }
}

impl<'v, const TAG_BITS: u32> TrEncoder<MaybeSample> for MaybeSampleEncoder<'v, TAG_BITS> {
    type Error = ProbeError;
    type Machine<'a> = ToyEncodeMachine<'a, 'v, MaybeEncodeGenerator<'v, TAG_BITS>>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        ToyEncodeMachine {
            generator: &mut self.generator,
            state: &mut self.state,
            config: self.config,
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动层错误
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

impl<TyMachineErr, TyIoErr> core::error::Error for DriveError<TyMachineErr, TyIoErr>
where
    TyMachineErr: core::error::Error + 'static,
    TyIoErr: core::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Machine(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Contract => None,
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 同步驱动（与正式测试相同的 trait 契约）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn encode_sync_<E, T, W>(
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
                    writer
                        .write_all(&buff[..pending])
                        .map_err(DriveError::Io)?;
                    pending = 0usize;
                }
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
                pending += written;
                writer
                    .write_all(&buff[..pending])
                    .map_err(DriveError::Io)?;
                return Ok(sum);
            }
            Err(err) => {
                let written = err.written();
                if pending + written > buff.len() {
                    return Err(DriveError::Contract);
                }
                pending += written;
                writer
                    .write_all(&buff[..pending])
                    .map_err(DriveError::Io)?;
                return Err(DriveError::Machine(err));
            }
        }
    }
}

fn decode_sync_<D, T, R>(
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
        Ok(()) => decoder
            .try_into_output()
            .map_err(|_| DriveError::Contract),
        Err(err) => Err(err),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 异步驱动（abs_buff；window_limit 强制窗口上界）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

async fn encode_async_<E, T, W, C>(
    encoder: &mut E,
    writer: &mut W,
    cancel: C,
    window_limit: usize,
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
                0usize => window_limit,
                needed => needed.min(window_limit),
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

async fn decode_async_<D, T, R, C>(
    mut decoder: D,
    reader: &mut R,
    cancel: C,
    window_limit: usize,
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
        let cap = match st.needed_count() {
            Some(needed) if needed > 0usize => needed.min(window_limit),
            _ => window_limit,
        };
        let demand = Demand::no_more_than(cap);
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
        Ok(()) => decoder
            .try_into_output()
            .map_err(|_| DriveError::Contract),
        Err(err) => Err(err),
    }
}

fn block_on_<F>(fut: F) -> F::Output
where
    F: core::future::Future,
{
    let mut fut = core::pin::pin!(fut);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    for _ in 0usize..4096usize {
        if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future 在 4096 次轮询内仍未就绪");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 场景工具
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

// `MessageConfig.tag_width` 在探针里只做「选择编译期 TAG_BITS」的测试开关；
// 产品机、parser、token writer 都只读 `TAG_BITS` / `TAG_WIDTH`，不读这个字段。
fn encode_sync_bytes_(sample: &MaybeSample, config: MessageConfig) -> Vec<u8> {
    match config.tag_width {
        TagWidth::U16 => encode_sync_bytes_w_::<16u32>(sample, config),
        TagWidth::U32 => encode_sync_bytes_w_::<32u32>(sample, config),
    }
}

fn encode_sync_bytes_w_<const TAG_BITS: u32>(
    sample: &MaybeSample,
    config: MessageConfig,
) -> Vec<u8> {
    let mut encoder = MaybeSampleEncoder::<TAG_BITS>::new_(sample, config);
    let mut out = Vec::new();
    encode_sync_(&mut encoder, &mut out).unwrap_or_else(|err| panic!("同步编码失败：{err}"));
    out
}

fn encode_async_bytes_(sample: &MaybeSample, config: MessageConfig, window_limit: usize) -> Vec<u8> {
    match config.tag_width {
        TagWidth::U16 => encode_async_bytes_w_::<16u32>(sample, config, window_limit),
        TagWidth::U32 => encode_async_bytes_w_::<32u32>(sample, config, window_limit),
    }
}

fn encode_async_bytes_w_<const TAG_BITS: u32>(
    sample: &MaybeSample,
    config: MessageConfig,
    window_limit: usize,
) -> Vec<u8> {
    let mut encoder = MaybeSampleEncoder::<TAG_BITS>::new_(sample, config);
    let mut buf = [0u8; 256usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(encode_async_(
        &mut encoder,
        &mut writer,
        NonCancellableToken::new(),
        window_limit,
    ))
    .unwrap_or_else(|err| panic!("异步编码失败：{err}"));
    buf[..sum].to_vec()
}

fn decode_sync_bytes_(
    bytes: &[u8],
    config: MessageConfig,
    capacity: usize,
) -> Result<MaybeSample, DriveError<ProbeError, std::io::Error>> {
    match config.tag_width {
        TagWidth::U16 => decode_sync_bytes_w_::<16u32>(bytes, config, capacity),
        TagWidth::U32 => decode_sync_bytes_w_::<32u32>(bytes, config, capacity),
    }
}

fn decode_sync_bytes_w_<const TAG_BITS: u32>(
    bytes: &[u8],
    config: MessageConfig,
    capacity: usize,
) -> Result<MaybeSample, DriveError<ProbeError, std::io::Error>> {
    let mut reader = std::io::BufReader::with_capacity(capacity, bytes);
    decode_sync_(MaybeSampleDecoder::<TAG_BITS>::new_(config), &mut reader)
}

fn decode_async_bytes_(
    bytes: &[u8],
    config: MessageConfig,
    window_limit: usize,
) -> Result<MaybeSample, ProbeError> {
    match config.tag_width {
        TagWidth::U16 => decode_async_bytes_w_::<16u32>(bytes, config, window_limit),
        TagWidth::U32 => decode_async_bytes_w_::<32u32>(bytes, config, window_limit),
    }
}

fn decode_async_bytes_w_<const TAG_BITS: u32>(
    bytes: &[u8],
    config: MessageConfig,
    window_limit: usize,
) -> Result<MaybeSample, ProbeError> {
    let mut reader = SliceBuffRead::new(bytes);
    match block_on_(decode_async_(
        MaybeSampleDecoder::<TAG_BITS>::new_(config),
        &mut reader,
        NonCancellableToken::new(),
        window_limit,
    )) {
        Ok(output) => Ok(output),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("异步解码出现设备/契约错误：{other:?}"),
    }
}

fn expect_machine_error_<T: core::fmt::Debug>(
    result: Result<T, DriveError<ProbeError, std::io::Error>>,
) -> ProbeError {
    match result {
        Err(DriveError::Machine(err)) => err,
        other => panic!("预期状态机错误，实际：{other:?}"),
    }
}

fn assert_same_sync_async_(
    label: &str,
    sample: &MaybeSample,
    config: MessageConfig,
    window_limit: usize,
) {
    let sync_bytes = encode_sync_bytes_(sample, config);
    let async_bytes = encode_async_bytes_(sample, config, window_limit);
    assert_eq!(sync_bytes, async_bytes, "{label}：同步/异步编码字节不同");

    let sync_out = decode_sync_bytes_(&sync_bytes, config, 1usize)
        .unwrap_or_else(|err| panic!("{label}：同步解码失败：{err}"));
    let async_out = decode_async_bytes_(&sync_bytes, config, window_limit)
        .unwrap_or_else(|err| panic!("{label}：异步解码失败：{err}"));
    assert_eq!(sync_out, *sample, "{label}：同步解码结果不符");
    assert_eq!(async_out, *sample, "{label}：异步解码结果不符");

    // 同一个产品机类型 `ToyDecodeMachine<'_, MaybeDecodeParser>` /
    // `ToyEncodeMachine<'_, '_, MaybeEncodeGenerator<'_>>` 同时服务两侧驱动；
    // 这里不复制产品机类型，也不存在 sync/async 分支。
    println!(
        "{label}: {} bytes, sync/async 一致（window={window_limit}）",
        sync_bytes.len()
    );
}

fn partial_sample_() -> MaybeSample {
    MaybeSample {
        a: Some(42u64),
        b: None,
        c: Some(vec![1u8, 2u8, 3u8]),
    }
}

fn full_sample_() -> MaybeSample {
    MaybeSample {
        a: Some(7u64),
        b: Some("hi".to_string()),
        c: Some(vec![9u8]),
    }
}

fn empty_sample_() -> MaybeSample {
    MaybeSample::default()
}

fn main() {
    // 1. Array + NullPlaceholder + Exact + Fixed：位置模式用 null 占位。
    let array_config = MessageConfig {
        layout: StructLayout::Array,
        tag_width: TagWidth::U32,
        option_repr: OptionRepr::Null,
        count: CountPolicy::Exact,
        allow_empty: true,
        order: OrderPolicy::Fixed,
        framed: true,
    };
    assert_same_sync_async_("Array/NullPlaceholder 部分 Some", &partial_sample_(), array_config, 1usize);
    assert_same_sync_async_("Array/NullPlaceholder 全 None", &empty_sample_(), array_config, 1usize);
    assert_same_sync_async_("Array/NullPlaceholder 全 Some", &full_sample_(), array_config, 1usize);

    let array_bytes = encode_sync_bytes_(&partial_sample_(), array_config);
    assert_eq!(
        array_bytes,
        vec![
            TAG_STRUCT_BEGIN,
            3u8,
            TAG_U64,
            0u8,
            0u8,
            0u8,
            0u8,
            0u8,
            0u8,
            0u8,
            42u8,
            TAG_NULL,
            TAG_BYTES,
            3u8,
            1u8,
            2u8,
            3u8,
            TAG_STRUCT_END,
        ],
        "Array 布局字节不符"
    );

    // 2. MapName + Absent + Range + Any：空容器 / 部分 Some。
    let map_any = MessageConfig::map_named_(OrderPolicy::Any);
    assert_same_sync_async_("MapName/Absent 空容器", &empty_sample_(), map_any, 1usize);
    assert_same_sync_async_("MapName/Absent 部分 Some", &partial_sample_(), map_any, 1usize);
    assert_same_sync_async_("MapName/Absent 全 Some", &full_sample_(), map_any, 1usize);

    let empty_bytes = encode_sync_bytes_(&empty_sample_(), map_any);
    assert_eq!(
        empty_bytes,
        vec![TAG_STRUCT_BEGIN, 0u8, TAG_STRUCT_END],
        "空 map 应为 begin(0)+end"
    );

    // 3. MapName + Absent + Fixed：允许跳过 Absent 字段，但不允许逆序。
    let map_fixed = MessageConfig::map_named_(OrderPolicy::Fixed);
    assert_same_sync_async_("MapName/Absent Fixed 子序列", &partial_sample_(), map_fixed, 1usize);

    let mut reversed = Vec::new();
    reversed.extend_from_slice(&[TAG_STRUCT_BEGIN, 2u8]);
    reversed.extend_from_slice(&[TAG_FIELD_NAME, 1u8, b'c', TAG_BYTES, 1u8, 9u8]);
    reversed.extend_from_slice(&[TAG_FIELD_NAME, 1u8, b'a', TAG_U64]);
    reversed.extend_from_slice(&0u64.to_be_bytes());
    reversed.push(TAG_STRUCT_END);
    let err = decode_sync_bytes_(&reversed, map_fixed, 1usize).expect_err("逆序必须失败");
    match err {
        DriveError::Machine(err) => {
            assert_eq!(err.kind, ErrorKind::Message(MessageError::OrderViolation));
        }
        other => panic!("预期状态机错误，实际：{other:?}"),
    }
    println!("Fixed 逆序错误：{err:?}");

    // 4. MapTag u16 / u32：同一个 parser，wire key 宽度由格式配置决定。
    let mut tag16 = MessageConfig::map_named_(OrderPolicy::Any);
    tag16.layout = StructLayout::MapTag;
    tag16.tag_width = TagWidth::U16;
    let bytes16 = encode_sync_bytes_(&partial_sample_(), tag16);
    assert_eq!(bytes16, encode_async_bytes_(&partial_sample_(), tag16, 1usize));
    assert_eq!(&bytes16[..3], &[TAG_STRUCT_BEGIN, 2u8, TAG_FIELD_TAG]);
    assert_eq!(
        &bytes16[3usize..5usize],
        &(TAG16[0] as u16).to_be_bytes(),
        "u16 tag 字节不符"
    );
    assert_eq!(
        decode_sync_bytes_(&bytes16, tag16, 1usize).expect("u16 tag 同步解码"),
        partial_sample_()
    );
    assert_eq!(
        decode_async_bytes_(&bytes16, tag16, 1usize).expect("u16 tag 异步解码"),
        partial_sample_()
    );

    let mut tag32 = tag16;
    tag32.tag_width = TagWidth::U32;
    let bytes32 = encode_sync_bytes_(&partial_sample_(), tag32);
    assert_eq!(bytes32, encode_async_bytes_(&partial_sample_(), tag32, 1usize));
    assert_eq!(
        &bytes32[3usize..7usize],
        &TAG32[0].to_be_bytes(),
        "u32 tag 字节不符"
    );
    assert_eq!(
        decode_sync_bytes_(&bytes32, tag32, 1usize).expect("u32 tag 同步解码"),
        partial_sample_()
    );
    assert_eq!(
        decode_async_bytes_(&bytes32, tag32, 1usize).expect("u32 tag 异步解码"),
        partial_sample_()
    );
    assert_ne!(bytes16.len(), bytes32.len(), "u16/u32 tag 长度应不同");

    // 用 u32 decoder 读 u16 字节流：宽度不匹配必须在 token 层暴露（不是静默错读）。
    let mismatch = decode_sync_bytes_(&bytes16, tag32, 1usize)
        .expect_err("宽度不匹配必须失败");
    println!("u16 字节流 + u32 parser：{mismatch:?}");
    println!(
        "MapTag: u16={} bytes, u32={} bytes",
        bytes16.len(),
        bytes32.len()
    );

    // 5. count = Exact / Range / Ignore，以及 allow_empty。
    let mut exact = map_any;
    exact.count = CountPolicy::Exact;
    let exact_err = expect_machine_error_(decode_sync_bytes_(
        &encode_sync_bytes_(&partial_sample_(), map_any),
        exact,
        1usize,
    ));
    assert_eq!(exact_err.kind, ErrorKind::CountMismatch);
    assert_eq!(exact_err.sum, 2usize, "count 错误偏移应在 count 字节之后");

    let mut range = map_any;
    range.count = CountPolicy::Range;
    let range_ok = decode_sync_bytes_(&encode_sync_bytes_(&partial_sample_(), map_any), range, 1usize)
        .expect("Range 应接受 0..=3");
    assert_eq!(range_ok, partial_sample_());

    let mut ignore = map_any;
    ignore.count = CountPolicy::Ignore;
    let mut bad_count = encode_sync_bytes_(&partial_sample_(), map_any);
    bad_count[1usize] = 0u8;
    let ignore_ok = decode_sync_bytes_(&bad_count, ignore, 1usize)
        .expect("Ignore 不应校验 count，parser 才是语义权威");
    assert_eq!(ignore_ok, partial_sample_());
    println!("Ignore + count=0 仍解出：{ignore_ok:?}");

    let mut no_empty = map_any;
    no_empty.allow_empty = false;
    let empty_err = expect_machine_error_(decode_sync_bytes_(&empty_bytes, no_empty, 1usize));
    assert_eq!(empty_err.kind, ErrorKind::EmptyNotAllowed);

    // 6. 未知字段 / 重复字段：第一版 Error。
    let mut unknown = encode_sync_bytes_(&partial_sample_(), map_any);
    // 偏移 2 是 field-name tag，3 是长度，4 才是首字符。
    unknown[4usize] = b'z';
    let unknown_err = expect_machine_error_(decode_sync_bytes_(&unknown, map_any, 1usize));
    assert_eq!(unknown_err.kind, ErrorKind::Message(MessageError::UnknownField));

    let mut duplicate = Vec::new();
    duplicate.extend_from_slice(&[TAG_STRUCT_BEGIN, 2u8]);
    duplicate.extend_from_slice(&[TAG_FIELD_NAME, 1u8, b'a', TAG_U64]);
    duplicate.extend_from_slice(&1u64.to_be_bytes());
    duplicate.extend_from_slice(&[TAG_FIELD_NAME, 1u8, b'a', TAG_U64]);
    duplicate.extend_from_slice(&2u64.to_be_bytes());
    duplicate.push(TAG_STRUCT_END);
    let duplicate_err = expect_machine_error_(decode_sync_bytes_(&duplicate, map_any, 1usize));
    assert_eq!(
        duplicate_err.kind,
        ErrorKind::Message(MessageError::DuplicateField)
    );

    // 7. MapName + Null：None 显式写 null，count = N。
    let map_null = MessageConfig {
        layout: StructLayout::MapName,
        tag_width: TagWidth::U32,
        option_repr: OptionRepr::Null,
        count: CountPolicy::Exact,
        allow_empty: true,
        order: OrderPolicy::Any,
        framed: true,
    };
    assert_same_sync_async_("MapName/Null 全 None", &empty_sample_(), map_null, 1usize);
    assert_same_sync_async_("MapName/Null 部分 Some", &partial_sample_(), map_null, 1usize);

    // 9. MP 风格：有 count、无 end tag；count 是结构长度，不是冗余提示。
    let mut mp_array = array_config;
    mp_array.framed = false;
    assert_same_sync_async_("MP Array 无 end", &partial_sample_(), mp_array, 1usize);
    assert_same_sync_async_("MP Array 全 None", &empty_sample_(), mp_array, 1usize);
    let mp_array_bytes = encode_sync_bytes_(&partial_sample_(), mp_array);
    assert_eq!(
        mp_array_bytes.len(),
        array_bytes.len() - 1usize,
        "无 end tag 应少 1 字节"
    );
    assert_eq!(&mp_array_bytes[..2], &[TAG_STRUCT_BEGIN, 3u8]);

    let mut mp_map = map_any;
    mp_map.framed = false;
    assert_same_sync_async_("MP MapName 空容器", &empty_sample_(), mp_map, 1usize);
    assert_same_sync_async_("MP MapName 部分 Some", &partial_sample_(), mp_map, 1usize);
    let mp_empty = encode_sync_bytes_(&empty_sample_(), mp_map);
    assert_eq!(mp_empty, vec![TAG_STRUCT_BEGIN, 0u8], "无 end tag 的空 map");
    assert_eq!(
        decode_sync_bytes_(&mp_empty, mp_map, 1usize).expect("无 end 空 map 解码"),
        empty_sample_()
    );

    let mut mp_tag16 = tag16;
    mp_tag16.framed = false;
    assert_same_sync_async_("MP MapTag u16 无 end", &partial_sample_(), mp_tag16, 1usize);
    let mut mp_tag32 = tag32;
    mp_tag32.framed = false;
    assert_same_sync_async_("MP MapTag u32 无 end", &partial_sample_(), mp_tag32, 1usize);

    // 8. 大窗口与 1 字节窗口结果一致。
    for config in [array_config, map_any, map_fixed, tag16, tag32, map_null] {
        let small = encode_sync_bytes_(&partial_sample_(), config);
        let large = encode_async_bytes_(&partial_sample_(), config, 7usize);
        assert_eq!(small, large, "大窗口异步编码字节不同");
        assert_eq!(
            decode_sync_bytes_(&small, config, 7usize).expect("大窗口同步解码"),
            decode_sync_bytes_(&small, config, 1usize).expect("1 字节同步解码")
        );
        assert_eq!(
            decode_async_bytes_(&small, config, 7usize).expect("大窗口异步解码"),
            decode_async_bytes_(&small, config, 1usize).expect("1 字节异步解码")
        );
    }

    println!("byte sm probe ok");
}
