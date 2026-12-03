//! 双层状态机：格式无关的复合层 + JSON 产品机。
//!
//! 复合层是手写的 `MaybeSample` parser / generator，只吃/吐语义原语；JSON
//! 产品机负责对象框架（`{`、`,`、`:`、`}`）并把标量/字符串/字节数组交给现有
//! `U64Decoder` / `StrDecoder` / `BytesDecoder` 叶子 codec。
//!
//! 当前覆盖解码方向：全 Optional、空容器、任意顺序、未知/重复字段、1 字节
//! 同步 + 真实异步驱动、错误偏移。编码方向与 MP 在后续提交接入。

use core::fmt;
use std::alloc::Global;

use abs_buff::{
    Demand, SliceBuffRead, TrBuffRead, TrBuffTryRead, buffer::TrSegmRef, error::TrTaggedError,
};
use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
use abs_denco::de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder};
use abs_str::String;
use json_denco::{
    JsonDecodeKind,
    de::{BytesDecoder, StrDecoder, U64Decoder},
};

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
// 两层之间的 trait（测试本地；正式名字待定）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

trait ProbeDecodeParser {
    type Output;

    fn start_(&self) -> DecodeAction;

    fn on_event_(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, MessageError>;

    fn finish_(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}

impl ProbeDecodeParser for MaybeDecodeParser {
    type Output = MaybeSample;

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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 产品机错误
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorKind {
    Json(JsonDecodeKind),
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
            "JSON 产品机错误（{:?}），本次读取 {}，累计 {} 字节",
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// JSON token 层：对象框架 + 叶子 codec
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    StructBegin,
    FieldOrEnd { after_value: bool },
    FieldName,
    Colon { kind: TokenKind },
    Value { kind: TokenKind },
    Done,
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
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, json_denco::JsonDecodeError> {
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

struct JsonDecodeState {
    stage: Stage,
    active: Option<LeafDecoder>,
    total: usize,
}

struct JsonMessageDecoder<'a, P: ProbeDecodeParser> {
    parser: &'a mut P,
    state: &'a mut JsonDecodeState,
}

impl<P: ProbeDecodeParser> JsonMessageDecoder<'_, P> {
    fn progress_(&mut self, read: usize, needed: usize) -> DecodeMachineStatus {
        self.state.total += read;
        DecodeMachineStatus::Progress { read, needed }
    }

    fn json_error_(&self, read: usize) -> ProbeError {
        ProbeError::new_(
            ErrorKind::Json(JsonDecodeKind::InvalidSyntax),
            read,
            self.state.total + read,
        )
    }

    fn advance_(&mut self, event: TokenEvent<'_>, read: usize) -> Result<DecodeAction, ProbeError> {
        self.parser
            .on_event_(event)
            .map_err(|err| ProbeError::new_(ErrorKind::Message(err), read, self.state.total + read))
    }

    fn on_leaf_done_(&mut self, leaf: LeafDecoder, read: usize) -> Result<(), ProbeError> {
        let output = match leaf.take_output_() {
            Ok(output) => output,
            Err(leaf) => {
                self.state.active = Some(leaf);
                return Err(self.json_error_(read));
            }
        };
        match self.state.stage {
            Stage::FieldName => {
                let LeafOutput::Str(name) = output else {
                    return Err(self.json_error_(read));
                };
                let action = self.advance_(TokenEvent::FieldKey(FieldKey::Name(&name)), read)?;
                match action {
                    DecodeAction::NeedValue { kind } => {
                        self.state.stage = Stage::Colon { kind };
                        Ok(())
                    }
                    _ => Err(self.json_error_(read)),
                }
            }
            Stage::Value { kind } => {
                let value = match (kind, output) {
                    (TokenKind::U64, LeafOutput::U64(value)) => Value::U64(value),
                    (TokenKind::String, LeafOutput::Str(value)) => Value::String(value),
                    (TokenKind::Bytes, LeafOutput::Bytes(value)) => Value::Bytes(value),
                    _ => return Err(self.json_error_(read)),
                };
                let action = self.advance_(TokenEvent::Value { kind, value }, read)?;
                match action {
                    DecodeAction::NeedField => {
                        self.state.stage = Stage::FieldOrEnd { after_value: true };
                        Ok(())
                    }
                    _ => Err(self.json_error_(read)),
                }
            }
            _ => Err(self.json_error_(read)),
        }
    }
}

impl<P: ProbeDecodeParser> TrDecodeMachine for JsonMessageDecoder<'_, P> {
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
                    Ok(DecodeMachineStatus::Progress {
                        read: leaf_read,
                        needed,
                    }) => {
                        read += leaf_read;
                        return Ok(self.progress_(read, needed));
                    }
                    Ok(DecodeMachineStatus::Success {
                        read: leaf_read, ..
                    }) => {
                        read += leaf_read;
                        let leaf = self.state.active.take().expect("active 存在");
                        self.on_leaf_done_(leaf, read)?;
                    }
                    Err(err) => {
                        let leaf_read = err.read();
                        return Err(ProbeError::new_(
                            ErrorKind::Json(err.kind()),
                            read + leaf_read,
                            self.state.total + read + leaf_read,
                        ));
                    }
                }
                continue;
            }
            match self.state.stage {
                Stage::StructBegin => {
                    let Some(&byte) = rx.get(read) else {
                        return Ok(self.progress_(read, 1usize));
                    };
                    if byte != b'{' {
                        return Err(self.json_error_(read));
                    }
                    read += 1usize;
                    let _ = self.advance_(TokenEvent::StructBegin { count: None }, read)?;
                    self.state.stage = Stage::FieldOrEnd { after_value: false };
                }
                Stage::FieldOrEnd { after_value } => {
                    let Some(&byte) = rx.get(read) else {
                        return Ok(self.progress_(read, 1usize));
                    };
                    match (after_value, byte) {
                        (_, b'}') => {
                            read += 1usize;
                            let _ = self.advance_(TokenEvent::StructEnd, read)?;
                            self.state.stage = Stage::Done;
                        }
                        (true, b',') => {
                            read += 1usize;
                            self.state.stage = Stage::FieldName;
                        }
                        (false, b'"') => {
                            // 不消费引号，交给字段名的 StrDecoder。
                            self.state.stage = Stage::FieldName;
                        }
                        _ => return Err(self.json_error_(read)),
                    }
                }
                Stage::FieldName => {
                    self.state.active = Some(LeafDecoder::Str(StrDecoder::new()));
                }
                Stage::Colon { kind } => {
                    let Some(&byte) = rx.get(read) else {
                        return Ok(self.progress_(read, 1usize));
                    };
                    if byte != b':' {
                        return Err(self.json_error_(read));
                    }
                    read += 1usize;
                    self.state.stage = Stage::Value { kind };
                }
                Stage::Value { kind } => {
                    self.state.active = Some(LeafDecoder::new_for_(kind));
                }
                Stage::Done => {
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

struct MaybeSampleDecoder {
    parser: MaybeDecodeParser,
    state: JsonDecodeState,
}

impl MaybeSampleDecoder {
    fn new_() -> Self {
        let parser = MaybeDecodeParser::new_(any_());
        assert_eq!(
            ProbeDecodeParser::start_(&parser),
            DecodeAction::NeedStructBegin
        );
        MaybeSampleDecoder {
            parser,
            state: JsonDecodeState {
                stage: Stage::StructBegin,
                active: None,
                total: 0usize,
            },
        }
    }
}

impl TrDecoder<MaybeSample> for MaybeSampleDecoder {
    type Error = ProbeError;
    type Machine<'a> = JsonMessageDecoder<'a, MaybeDecodeParser>;
    type Output = MaybeSample;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonMessageDecoder {
            parser: &mut self.parser,
            state: &mut self.state,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state.stage != Stage::Done {
            return Err(self);
        }
        let MaybeSampleDecoder { parser, state } = self;
        match ProbeDecodeParser::finish_(parser) {
            Ok(sample) => Ok(sample),
            Err(parser) => Err(MaybeSampleDecoder { parser, state }),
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
        Ok(()) => decoder.try_into_output().map_err(|_| DriveError::Contract),
        Err(err) => Err(err),
    }
}

async fn decode_async_<D, T, R, C>(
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
        // 强制 1 字节窗口：needed 只是提示，状态机必须支持任意窗口。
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

fn block_on_<F>(fut: F) -> F::Output
where
    F: core::future::Future,
{
    let mut fut = core::pin::pin!(fut);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    for _ in 0usize..8192usize {
        if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future 在 8192 次轮询内仍未就绪");
}

fn decode_sync_bytes_(bytes: &[u8]) -> Result<MaybeSample, ProbeError> {
    let mut reader = std::io::BufReader::with_capacity(1usize, bytes);
    match decode_sync_(MaybeSampleDecoder::new_(), &mut reader) {
        Ok(sample) => Ok(sample),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("同步解码出现设备/契约错误：{other:?}"),
    }
}

fn decode_async_bytes_(bytes: &[u8]) -> Result<MaybeSample, ProbeError> {
    let mut reader = SliceBuffRead::new(bytes);
    match block_on_(decode_async_(
        MaybeSampleDecoder::new_(),
        &mut reader,
        NonCancellableToken::new(),
    )) {
        Ok(sample) => Ok(sample),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("异步解码出现设备/契约错误：{other:?}"),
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
    assert_eq!(
        ProbeDecodeParser::start_(&parser),
        DecodeAction::NeedStructBegin
    );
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

/// 验证完整 JSON 对象在 1 字节同步/异步驱动下得到同一输出。
/// Verify a full JSON object decodes identically under 1-byte sync/async drivers.
///
/// - 测试目标 / Goal：同一个 `MaybeSampleDecoder` 产品机同时服务同步与异步驱动。
///   / One `MaybeSampleDecoder` product machine serves both driver families.
/// - 测试手段 / Method：输入 `{"id":42,"name":"hi","data":[1,2,3]}`；同步用
///   `BufReader(1)`，异步用 `abs_buff` + 1 字节 demand。
///   / Decode the object with `BufReader(1)` and with `abs_buff` at 1-byte demand.
/// - 判定标准 / Criteria：两侧输出都等于完整 `MaybeSample`。
///   / Both outputs equal the full `MaybeSample`.
#[test]
fn decode_json_full_sync_async_1byte_() {
    let bytes = br#"{"id":42,"name":"hi","data":[1,2,3]}"#;
    let expected = MaybeSample {
        id: Some(42u64),
        name: Some(String::from("hi")),
        data: Some(vec![1u8, 2u8, 3u8]),
    };
    assert_eq!(decode_sync_bytes_(bytes).expect("同步全字段"), expected);
    assert_eq!(decode_async_bytes_(bytes).expect("异步全字段"), expected);
}

/// 验证空 JSON 对象在 1 字节同步/异步驱动下都得到全 None。
/// Verify an empty JSON object yields all `None` under both 1-byte drivers.
///
/// - 测试目标 / Goal：全 Optional 空容器的 token 层与 parser 协作。
///   / Token layer + parser cooperation for a fully optional empty container.
/// - 测试手段 / Method：输入 `{}`，分别走同步与异步驱动。
///   / Decode `{}` through the sync and async drivers.
/// - 判定标准 / Criteria：两侧都等于 `MaybeSample::empty_()`。
///   / Both equal `MaybeSample::empty_()`.
#[test]
fn decode_json_empty_object_() {
    assert_eq!(
        decode_sync_bytes_(br#"{}"#).expect("同步空对象"),
        MaybeSample::empty_()
    );
    assert_eq!(
        decode_async_bytes_(br#"{}"#).expect("异步空对象"),
        MaybeSample::empty_()
    );
}

/// 验证 JSON 对象任意顺序/部分字段的 token 层与 parser。
/// Verify partial fields in any order through the JSON token layer.
///
/// - 测试目标 / Goal：JSON 对象天然 Any；缺失字段保持 None。
///   / JSON objects are `Any`; missing fields stay `None`.
/// - 测试手段 / Method：输入 `{"data":[9],"id":7}`，走同步/异步驱动。
///   / Decode `{"data":[9],"id":7}` with both drivers.
/// - 判定标准 / Criteria：id 与 data 为 Some，name 为 None。
///   / `id` and `data` are `Some`; `name` is `None`.
#[test]
fn decode_json_partial_any_order_() {
    let bytes = br#"{"data":[9],"id":7}"#;
    let expected = MaybeSample {
        id: Some(7u64),
        name: None,
        data: Some(vec![9u8]),
    };
    assert_eq!(decode_sync_bytes_(bytes).expect("同步部分字段"), expected);
    assert_eq!(decode_async_bytes_(bytes).expect("异步部分字段"), expected);
}

/// 验证未知字段与重复字段在 JSON 产品机里仍是语义错误。
/// Verify unknown and duplicate fields remain semantic errors in the JSON machine.
///
/// - 测试目标 / Goal：token 层把名字交给 parser，parser 负责 key 语义。
///   / The token layer passes names to the parser, which owns key semantics.
/// - 测试手段 / Method：分别解码 `{"z":1}` 与 `{"id":1,"id":2}`。
///   / Decode `{"z":1}` and `{"id":1,"id":2}`.
/// - 判定标准 / Criteria：错误 kind 分别是 `UnknownField` / `DuplicateField`，
///   且未知字段的绝对偏移是 4。
///   / Kinds are `UnknownField` / `DuplicateField`; the unknown-field absolute
///   offset is 4.
#[test]
fn decode_json_unknown_duplicate_() {
    let unknown = decode_sync_bytes_(br#"{"z":1}"#).expect_err("未知字段");
    assert_eq!(unknown.kind, ErrorKind::Message(MessageError::UnknownField));
    assert_eq!(unknown.sum, 4usize);

    let duplicate = decode_sync_bytes_(br#"{"id":1,"id":2}"#).expect_err("重复字段");
    assert_eq!(
        duplicate.kind,
        ErrorKind::Message(MessageError::DuplicateField)
    );
}

/// 验证叶子 codec 的错误 kind 与偏移能透传到产品机。
/// Verify leaf-codec error kind and offset propagate through the product machine.
///
/// - 测试目标 / Goal：`U64Decoder` 的 `NumberOverflow` 不被产品机吞掉。
///   / The product machine does not swallow `U64Decoder`'s `NumberOverflow`.
/// - 测试手段 / Method：解码一个超过 u64 范围的数字。
///   / Decode a number larger than `u64::MAX`.
/// - 判定标准 / Criteria：错误 kind 是 `Json(NumberOverflow)`，偏移在数字内。
///   / The kind is `Json(NumberOverflow)` and the offset lies inside the number.
#[test]
fn decode_json_number_overflow_() {
    let err =
        decode_sync_bytes_(br#"{"id":999999999999999999999999999999}"#).expect_err("数字溢出");
    assert_eq!(err.kind, ErrorKind::Json(JsonDecodeKind::NumberOverflow));
    assert!(err.sum >= 6usize && err.sum < 40usize);
}
