//! 双层状态机：MP Array（位置 + NullPlaceholder）产品机。
//!
//! 复合层是手写的 `MaybeSample` parser / generator；MP 产品机负责 array header
//! 与 nil token，并把 u64/str/bin 交给现有 `mp_denco` 叶子 codec。
//!
//! 当前覆盖 Array：count = Exact、Fixed 顺序、全 Optional（None 写 nil）、
//! 1 字节同步 + 真实异步驱动、编码/解码往返。MapName / MapTag 在下一步接入。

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
// 语义原语
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    U64,
    String,
    Bytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKey {
    Index(usize),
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
    StructBegin { count: Option<usize> },
    FieldKey(FieldKey),
    Value { kind: TokenKind, value: Value },
    StructEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeAction {
    NeedStructBegin,
    NeedField,
    NeedValue { kind: TokenKind },
    Done,
}

/// 编码侧字段身份；Array 只用 index，tag 供后续 MapTag 使用。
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
    MissingField,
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：解码 parser（Array + NullPlaceholder + Fixed）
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
    state: ParserState,
    accepted: usize,
    seen: [bool; FIELD_COUNT],
    id: Option<Option<u64>>,
    name: Option<Option<String<Global>>>,
    data: Option<Option<Vec<u8>>>,
}

impl MaybeDecodeParser {
    fn new_() -> Self {
        MaybeDecodeParser {
            state: ParserState::Start,
            accepted: 0usize,
            seen: [false; FIELD_COUNT],
            id: None,
            name: None,
            data: None,
        }
    }

    fn start_(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin
    }

    fn on_event_(&mut self, event: TokenEvent) -> Result<DecodeAction, MessageError> {
        match (self.state, event) {
            (ParserState::Start, TokenEvent::StructBegin { count: _ }) => {
                self.state = ParserState::Fields;
                Ok(DecodeAction::NeedField)
            }
            (ParserState::Fields, TokenEvent::FieldKey(FieldKey::Index(field))) => {
                if field != self.accepted || field >= FIELD_COUNT {
                    return Err(MessageError::OrderViolation);
                }
                self.accepted += 1usize;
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
                    (0usize, Value::Null) => self.id = Some(None),
                    (0usize, Value::U64(value)) => self.id = Some(Some(value)),
                    (1usize, Value::Null) => self.name = Some(None),
                    (1usize, Value::String(value)) => self.name = Some(Some(value)),
                    (2usize, Value::Null) => self.data = Some(None),
                    (2usize, Value::Bytes(value)) => self.data = Some(Some(value)),
                    _ => return Err(MessageError::WrongType),
                }
                self.seen[field] = true;
                self.state = ParserState::Fields;
                Ok(DecodeAction::NeedField)
            }
            (ParserState::Fields, TokenEvent::StructEnd) => {
                if !self.seen.iter().all(|seen| *seen) {
                    return Err(MessageError::MissingField);
                }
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
            id: self.id.unwrap_or(None),
            name: self.name.unwrap_or(None),
            data: self.data.unwrap_or(None),
        })
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：编码 generator（Array + NullPlaceholder）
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

    fn value_for_(&self, field: usize) -> ValueRef<'v> {
        match field {
            0usize => self.value.id.map(ValueRef::U64).unwrap_or(ValueRef::Null),
            1usize => self
                .value
                .name
                .as_ref()
                .map(|value| ValueRef::String(value))
                .unwrap_or(ValueRef::Null),
            _ => self
                .value
                .data
                .as_ref()
                .map(|value| ValueRef::Bytes(value.as_slice()))
                .unwrap_or(ValueRef::Null),
        }
    }

    fn next_(&mut self) -> EncodeAction<'v> {
        match self.state {
            GenState::Start => EncodeAction::WriteStructBegin { count: FIELD_COUNT },
            GenState::Field { cursor } => {
                if cursor == FIELD_COUNT {
                    self.state = GenState::End;
                    return EncodeAction::WriteStructEnd;
                }
                self.pending = Some(cursor);
                EncodeAction::WriteField {
                    field: field_ref_(cursor),
                    kind: FIELD_KINDS[cursor],
                    value: self.value_for_(cursor),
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
// 两层之间的 trait（测试本地）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

trait ProbeDecodeParser {
    type Output;
    const FIELD_COUNT: usize;

    fn start_(&self) -> DecodeAction;

    fn on_event_(&mut self, event: TokenEvent) -> Result<DecodeAction, MessageError>;

    fn finish_(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}

trait ProbeEncodeGenerator<'v> {
    fn next_(&mut self) -> EncodeAction<'v>;

    fn ack_(&mut self, ack: EncodeAck);
}

impl ProbeDecodeParser for MaybeDecodeParser {
    type Output = MaybeSample;
    const FIELD_COUNT: usize = FIELD_COUNT;

    fn start_(&self) -> DecodeAction {
        MaybeDecodeParser::start_(self)
    }

    fn on_event_(&mut self, event: TokenEvent) -> Result<DecodeAction, MessageError> {
        MaybeDecodeParser::on_event_(self, event)
    }

    fn finish_(self) -> Result<Self::Output, Self> {
        MaybeDecodeParser::finish_(self)
    }
}

impl<'v> ProbeEncodeGenerator<'v> for MaybeEncodeGenerator<'v> {
    fn next_(&mut self) -> EncodeAction<'v> {
        MaybeEncodeGenerator::next_(self)
    }

    fn ack_(&mut self, ack: EncodeAck) {
        MaybeEncodeGenerator::ack_(self, ack)
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 产品机错误
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorKind {
    Mp(MpDecodeKind),
    Message(MessageError),
    CountMismatch,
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
            "MP 产品机错误（{:?}），本次读取 {}，累计 {} 字节",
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
            "MP 编码产品机错误（{:?}），本次写入 {}，累计 {} 字节",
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
// MP token 层：array header、nil、叶子 codec
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct TokenError {
    kind: ErrorKind,
    read: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderStage {
    Tag,
    Len16,
    Len32,
}

struct ArrayHeaderDec {
    stage: HeaderStage,
    pos: usize,
    buf: [u8; 4usize],
}

impl ArrayHeaderDec {
    fn new_() -> Self {
        ArrayHeaderDec {
            stage: HeaderStage::Tag,
            pos: 0usize,
            buf: [0u8; 4usize],
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TokenStatus, TokenError> {
        let mut read = 0usize;
        loop {
            match self.stage {
                HeaderStage::Tag => {
                    let Some(&tag) = rx.get(read) else {
                        return Ok(TokenStatus::Progress {
                            read,
                            needed: 1usize,
                        });
                    };
                    read += 1usize;
                    match tag {
                        0x90u8..=0x9fu8 => {
                            return Ok(TokenStatus::Done {
                                read,
                                count: (tag & 0x0fu8) as usize,
                            });
                        }
                        0xdcu8 => self.stage = HeaderStage::Len16,
                        0xddu8 => self.stage = HeaderStage::Len32,
                        _ => {
                            return Err(TokenError {
                                kind: ErrorKind::Mp(MpDecodeKind::InvalidTag),
                                read: read - 1usize,
                            });
                        }
                    }
                }
                HeaderStage::Len16 | HeaderStage::Len32 => {
                    let width = if self.stage == HeaderStage::Len16 {
                        2usize
                    } else {
                        4usize
                    };
                    while read < rx.len() && self.pos < width {
                        self.buf[self.pos] = rx[read];
                        self.pos += 1usize;
                        read += 1usize;
                    }
                    if self.pos < width {
                        return Ok(TokenStatus::Progress {
                            read,
                            needed: width - self.pos,
                        });
                    }
                    let count = if width == 2usize {
                        u16::from_be_bytes([self.buf[0], self.buf[1]]) as usize
                    } else {
                        u32::from_be_bytes(self.buf) as usize
                    };
                    return Ok(TokenStatus::Done { read, count });
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenStatus {
    Progress { read: usize, needed: usize },
    Done { read: usize, count: usize },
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    StructBegin,
    FieldKey,
    Value { kind: TokenKind },
    Done,
}

struct MpDecodeState {
    stage: Stage,
    header: ArrayHeaderDec,
    active: Option<LeafDecoder>,
    total: usize,
    entries: usize,
    declared_count: Option<usize>,
}

struct MpMessageDecoder<'a, P: ProbeDecodeParser> {
    parser: &'a mut P,
    state: &'a mut MpDecodeState,
}

impl<P: ProbeDecodeParser> MpMessageDecoder<'_, P> {
    fn progress_(&mut self, read: usize, needed: usize) -> DecodeMachineStatus {
        self.state.total += read;
        DecodeMachineStatus::Progress { read, needed }
    }

    fn advance_(&mut self, event: TokenEvent, read: usize) -> Result<DecodeAction, ProbeError> {
        self.parser
            .on_event_(event)
            .map_err(|err| ProbeError::new_(ErrorKind::Message(err), read, self.state.total + read))
    }

    fn on_leaf_done_(&mut self, leaf: LeafDecoder, read: usize) -> Result<(), ProbeError> {
        let kind = match self.state.stage {
            Stage::Value { kind } => kind,
            _ => {
                return Err(ProbeError::new_(
                    ErrorKind::Message(MessageError::UnexpectedToken),
                    read,
                    self.state.total + read,
                ));
            }
        };
        let output = match leaf.take_output_() {
            Ok(output) => output,
            Err(leaf) => {
                self.state.active = Some(leaf);
                return Err(ProbeError::new_(
                    ErrorKind::Mp(MpDecodeKind::InvalidTag),
                    read,
                    self.state.total + read,
                ));
            }
        };
        let value = match (kind, output) {
            (TokenKind::U64, LeafOutput::U64(value)) => Value::U64(value),
            (TokenKind::String, LeafOutput::Str(value)) => Value::String(value),
            (TokenKind::Bytes, LeafOutput::Bytes(value)) => Value::Bytes(value),
            _ => {
                return Err(ProbeError::new_(
                    ErrorKind::Message(MessageError::WrongType),
                    read,
                    self.state.total + read,
                ));
            }
        };
        let action = self.advance_(TokenEvent::Value { kind, value }, read)?;
        match action {
            DecodeAction::NeedField => {
                self.state.stage = Stage::FieldKey;
                Ok(())
            }
            _ => Err(ProbeError::new_(
                ErrorKind::Message(MessageError::UnexpectedToken),
                read,
                self.state.total + read,
            )),
        }
    }
}

impl<P: ProbeDecodeParser> TrDecodeMachine for MpMessageDecoder<'_, P> {
    type Error = ProbeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        loop {
            if self.state.active.is_some() {
                let status = {
                    let leaf = self.state.active.as_mut().expect("active 存在");
                    leaf.feed_(&rx[read..])
                };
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
                            ErrorKind::Mp(err.kind()),
                            read + leaf_read,
                            self.state.total + read + leaf_read,
                        ));
                    }
                }
                continue;
            }
            match self.state.stage {
                Stage::StructBegin => {
                    let status = self.state.header.feed_(&rx[read..]);
                    match status {
                        Ok(TokenStatus::Progress {
                            read: header_read,
                            needed,
                        }) => {
                            read += header_read;
                            return Ok(self.progress_(read, needed));
                        }
                        Ok(TokenStatus::Done {
                            read: header_read,
                            count,
                        }) => {
                            read += header_read;
                            if count != P::FIELD_COUNT {
                                return Err(ProbeError::new_(
                                    ErrorKind::CountMismatch,
                                    read,
                                    self.state.total + read,
                                ));
                            }
                            self.state.declared_count = Some(count);
                            let _ = self
                                .advance_(TokenEvent::StructBegin { count: Some(count) }, read)?;
                            self.state.stage = Stage::FieldKey;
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
                Stage::FieldKey => {
                    if self.state.entries >= self.state.declared_count.unwrap_or(0usize) {
                        let _ = self.advance_(TokenEvent::StructEnd, read)?;
                        self.state.stage = Stage::Done;
                        continue;
                    }
                    let index = self.state.entries;
                    self.state.entries += 1usize;
                    let action =
                        self.advance_(TokenEvent::FieldKey(FieldKey::Index(index)), read)?;
                    match action {
                        DecodeAction::NeedValue { kind } => {
                            self.state.stage = Stage::Value { kind };
                        }
                        _ => {
                            return Err(ProbeError::new_(
                                ErrorKind::Message(MessageError::UnexpectedToken),
                                read,
                                self.state.total + read,
                            ));
                        }
                    }
                }
                Stage::Value { kind } => {
                    let Some(&tag) = rx.get(read) else {
                        return Ok(self.progress_(read, 1usize));
                    };
                    if tag == 0xc0u8 {
                        read += 1usize;
                        let action = self.advance_(
                            TokenEvent::Value {
                                kind,
                                value: Value::Null,
                            },
                            read,
                        )?;
                        match action {
                            DecodeAction::NeedField => {
                                self.state.stage = Stage::FieldKey;
                            }
                            _ => {
                                return Err(ProbeError::new_(
                                    ErrorKind::Message(MessageError::UnexpectedToken),
                                    read,
                                    self.state.total + read,
                                ));
                            }
                        }
                    } else {
                        self.state.active = Some(LeafDecoder::new_for_(kind));
                    }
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
    state: MpDecodeState,
}

impl MaybeSampleDecoder {
    fn new_() -> Self {
        let parser = MaybeDecodeParser::new_();
        assert_eq!(
            ProbeDecodeParser::start_(&parser),
            DecodeAction::NeedStructBegin
        );
        MaybeSampleDecoder {
            parser,
            state: MpDecodeState {
                stage: Stage::StructBegin,
                header: ArrayHeaderDec::new_(),
                active: None,
                total: 0usize,
                entries: 0usize,
                declared_count: None,
            },
        }
    }
}

impl TrDecoder<MaybeSample> for MaybeSampleDecoder {
    type Error = ProbeError;
    type Machine<'a> = MpMessageDecoder<'a, MaybeDecodeParser>;
    type Output = MaybeSample;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpMessageDecoder {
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
// 编码：array header + nil + 叶子 codec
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

enum LeafEncoder<'v> {
    U64(U64Encoder),
    Str(StrEncoder<'v>),
    Bytes(BytesEncoder<'v>),
}

impl<'v> LeafEncoder<'v> {
    fn new_(value: ValueRef<'v>) -> Self {
        match value {
            ValueRef::U64(value) => LeafEncoder::U64(U64Encoder::new(value)),
            ValueRef::String(value) => LeafEncoder::Str(StrEncoder::new(value)),
            ValueRef::Bytes(value) => LeafEncoder::Bytes(BytesEncoder::new(value)),
            ValueRef::Null => unreachable!("Null 由 ValueWriter::Nil 处理"),
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        match self {
            LeafEncoder::U64(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Str(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Bytes(encoder) => encoder.machine().feed(tx),
        }
    }
}

struct HeaderWriter {
    bytes: [u8; 5usize],
    len: usize,
    pos: usize,
}

impl HeaderWriter {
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

enum ValueWriter<'v> {
    Nil { pos: usize },
    Leaf(LeafEncoder<'v>),
}

impl<'v> ValueWriter<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, WriterError> {
        match self {
            ValueWriter::Nil { pos } => {
                if *pos == 0usize {
                    if tx.is_empty() {
                        return Ok(EncodeTokenStatus::Progress {
                            written: 0usize,
                            needed: 1usize,
                        });
                    }
                    tx[0] = 0xc0u8;
                    *pos = 1usize;
                    return Ok(EncodeTokenStatus::Done { written: 1usize });
                }
                Ok(EncodeTokenStatus::Done { written: 0usize })
            }
            ValueWriter::Leaf(encoder) => match encoder.feed_(tx) {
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
        }
    }
}

enum MpTokenWriter<'v> {
    Header(HeaderWriter),
    Value(ValueWriter<'v>),
    Noop,
}

impl<'v> MpTokenWriter<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, WriterError> {
        match self {
            MpTokenWriter::Header(writer) => Ok(writer.feed_(tx)),
            MpTokenWriter::Value(writer) => writer.feed_(tx),
            MpTokenWriter::Noop => Ok(EncodeTokenStatus::Done { written: 0usize }),
        }
    }
}

struct MpEncodeState<'v> {
    active: Option<(MpTokenWriter<'v>, EncodeAck)>,
    total: usize,
}

struct MpMessageEncoder<'a, 'v, G: ProbeEncodeGenerator<'v>> {
    generator: &'a mut G,
    state: &'a mut MpEncodeState<'v>,
}

fn make_writer_<'v, G: ProbeEncodeGenerator<'v>>(
    action: EncodeAction<'v>,
) -> (MpTokenWriter<'v>, EncodeAck) {
    match action {
        EncodeAction::WriteStructBegin { count } => {
            let (bytes, len) = array_header_(count);
            (
                MpTokenWriter::Header(HeaderWriter {
                    bytes,
                    len,
                    pos: 0usize,
                }),
                EncodeAck::StructBegin,
            )
        }
        EncodeAction::WriteField {
            field: _,
            kind: _,
            value,
        } => {
            let writer = match value {
                ValueRef::Null => ValueWriter::Nil { pos: 0usize },
                value => ValueWriter::Leaf(LeafEncoder::new_(value)),
            };
            (MpTokenWriter::Value(writer), EncodeAck::Field)
        }
        EncodeAction::WriteStructEnd => (MpTokenWriter::Noop, EncodeAck::StructEnd),
        EncodeAction::Done => unreachable!("Done 不创建 writer"),
    }
}

impl<'v, G: ProbeEncodeGenerator<'v>> TrEncodeMachine for MpMessageEncoder<'_, 'v, G> {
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
                    let (writer, ack) = make_writer_::<G>(action);
                    self.state.active = Some((writer, ack));
                }
            }
        }
    }
}

struct MaybeSampleEncoder<'v> {
    generator: MaybeEncodeGenerator<'v>,
    state: MpEncodeState<'v>,
}

impl<'v> MaybeSampleEncoder<'v> {
    fn new_(value: &'v MaybeSample) -> Self {
        MaybeSampleEncoder {
            generator: MaybeEncodeGenerator::new_(value),
            state: MpEncodeState {
                active: None,
                total: 0usize,
            },
        }
    }
}

impl<'v> TrEncoder<MaybeSample> for MaybeSampleEncoder<'v> {
    type Error = EncodeProbeError;
    type Machine<'a>
        = MpMessageEncoder<'a, 'v, MaybeEncodeGenerator<'v>>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpMessageEncoder {
            generator: &mut self.generator,
            state: &mut self.state,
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

async fn encode_async_<E, T, W, C>(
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

fn encode_sync_result_(
    sample: &MaybeSample,
) -> Result<Vec<u8>, DriveError<EncodeProbeError, std::io::Error>> {
    let mut encoder = MaybeSampleEncoder::new_(sample);
    let mut out = Vec::new();
    encode_sync_(&mut encoder, &mut out)?;
    Ok(out)
}

fn encode_sync_bytes_(sample: &MaybeSample) -> Vec<u8> {
    match encode_sync_result_(sample) {
        Ok(bytes) => bytes,
        Err(err) => panic!("同步编码失败：{err}"),
    }
}

fn encode_async_bytes_(sample: &MaybeSample) -> Vec<u8> {
    let mut encoder = MaybeSampleEncoder::new_(sample);
    let mut buf = [0u8; 256usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(encode_async_(
        &mut encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("异步编码失败：{err}"));
    buf[..sum].to_vec()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn full_sample_() -> MaybeSample {
    MaybeSample {
        id: Some(42u64),
        name: Some(String::from("hi")),
        data: Some(vec![1u8, 2u8, 3u8]),
    }
}

fn partial_sample_() -> MaybeSample {
    MaybeSample {
        id: Some(42u64),
        name: None,
        data: Some(vec![1u8, 2u8, 3u8]),
    }
}

/// 验证完整 MP Array 在 1 字节同步/异步驱动下解出同一结果。
/// Verify a full MP array decodes identically under 1-byte sync/async drivers.
///
/// - 测试目标 / Goal：Array 产品机用 array header + 叶子 codec 完成解码。
///   / The array product machine decodes via the array header and leaf codecs.
/// - 测试手段 / Method：输入 `[0x93, 42, "hi", bin [1,2,3]]`，同步 `BufReader(1)`
///   与 `abs_buff` 1 字节 demand 各跑一次。
///   / Decode the bytes with `BufReader(1)` and 1-byte `abs_buff` demand.
/// - 判定标准 / Criteria：两侧都等于完整 `MaybeSample`。
///   / Both equal the full `MaybeSample`.
#[test]
fn decode_mp_array_full_sync_async_1byte_() {
    let bytes = [
        0x93u8, 0x2au8, 0xa2u8, b'h', b'i', 0xc4u8, 0x03u8, 1u8, 2u8, 3u8,
    ];
    assert_eq!(
        decode_sync_bytes_(&bytes).expect("同步全字段"),
        full_sample_()
    );
    assert_eq!(
        decode_async_bytes_(&bytes).expect("异步全字段"),
        full_sample_()
    );
}

/// 验证 None 位置写成 MP nil 后能解回 None。
/// Verify `None` positions encoded as MP nil decode back to `None`.
///
/// - 测试目标 / Goal：NullPlaceholder 的 nil token 与位置槽位对应。
///   / The nil token maps to the positional slot.
/// - 测试手段 / Method：输入 `[0x93, 42, nil, bin [1,2,3]]`。
///   / Decode `[0x93, 42, nil, bin [1,2,3]]`.
/// - 判定标准 / Criteria：name 为 None，id/data 为 Some。
///   / `name` is `None`; `id`/`data` are `Some`.
#[test]
fn decode_mp_array_partial_null_() {
    let bytes = [0x93u8, 0x2au8, 0xc0u8, 0xc4u8, 0x03u8, 1u8, 2u8, 3u8];
    assert_eq!(
        decode_sync_bytes_(&bytes).expect("同步部分字段"),
        partial_sample_()
    );
    assert_eq!(
        decode_async_bytes_(&bytes).expect("异步部分字段"),
        partial_sample_()
    );
    assert_eq!(
        decode_sync_bytes_(&[0x93u8, 0xc0u8, 0xc0u8, 0xc0u8]).expect("全 None"),
        MaybeSample::empty_()
    );
}

/// 验证 Array 编码写出 fixarray header、值/nil，并与异步一致。
/// Verify array encoding writes fixarray + values/nil identically under both
/// drivers.
///
/// - 测试目标 / Goal：generator 的 count 与 token 层 header 一致。
///   / Generator count matches the token-layer header.
/// - 测试手段 / Method：编码完整与部分样例，比较同步/异步字节并解码回读。
///   / Encode full/partial samples, compare sync/async bytes, decode back.
/// - 判定标准 / Criteria：字节等于预期 MP；解码结果等于原值。
///   / Bytes equal the expected MP; decoding yields the original.
#[test]
fn encode_mp_array_full_partial_() {
    let full = full_sample_();
    let full_bytes = [
        0x93u8, 0x2au8, 0xa2u8, b'h', b'i', 0xc4u8, 0x03u8, 1u8, 2u8, 3u8,
    ];
    assert_eq!(encode_sync_bytes_(&full), full_bytes);
    assert_eq!(encode_async_bytes_(&full), full_bytes);
    assert_eq!(decode_sync_bytes_(&full_bytes).expect("完整往返"), full);

    let partial = partial_sample_();
    let partial_bytes = [0x93u8, 0x2au8, 0xc0u8, 0xc4u8, 0x03u8, 1u8, 2u8, 3u8];
    assert_eq!(encode_sync_bytes_(&partial), partial_bytes);
    assert_eq!(encode_async_bytes_(&partial), partial_bytes);
    assert_eq!(
        decode_sync_bytes_(&partial_bytes).expect("部分往返"),
        partial
    );

    assert_eq!(
        encode_sync_bytes_(&MaybeSample::empty_()),
        [0x93u8, 0xc0u8, 0xc0u8, 0xc0u8]
    );
}

/// 验证 Array 的 Exact count 与字段数不一致时在 header 后报错。
/// Verify an `Exact` count mismatch fails right after the header.
///
/// - 测试目标 / Goal：count 是结构长度，token 层在 header 后校验。
///   / Count is structural length; the token layer validates it after the header.
/// - 测试手段 / Method：把 header 改成 `0x92`，但后面仍有 3 个值。
///   / Change the header to `0x92` while keeping 3 values.
/// - 判定标准 / Criteria：错误 kind 是 `CountMismatch`，偏移是 1。
///   / The kind is `CountMismatch` and the offset is 1.
#[test]
fn decode_mp_array_count_mismatch_() {
    let bytes = [
        0x92u8, 0x2au8, 0xa2u8, b'h', b'i', 0xc4u8, 0x03u8, 1u8, 2u8, 3u8,
    ];
    let err = decode_sync_bytes_(&bytes).expect_err("count 不匹配必须失败");
    assert_eq!(err.kind, ErrorKind::CountMismatch);
    assert_eq!(err.sum, 1usize);
}
