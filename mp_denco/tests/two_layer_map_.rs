//! 双层状态机：MP Map（MapName / MapTag u16/u32）产品机。
//!
//! 复合层是手写的全 Optional `MaybeSample` parser / generator；MP 产品机负责
//! map header 与字段 key，并把 u64/str/bin 交给现有叶子 codec。
//!
//! 覆盖：MapName、MapTag u16/u32、Range count、allow_empty、未知/重复字段、
//! 1 字节同步 + 真实异步驱动、编码/解码往返。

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
enum FieldKey<'k> {
    Name(&'k str),
    Tag(u32),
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
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// schema 与 tag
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

const fn tag_width_of_bits_(bits: u32) -> TagWidth {
    match bits {
        16u32 => TagWidth::U16,
        32u32 => TagWidth::U32,
        _ => panic!("tag 宽度只支持 16/32"),
    }
}

fn tag_of_(width: TagWidth, field: usize) -> u32 {
    match width {
        TagWidth::U16 => TAG16[field],
        TagWidth::U32 => TAG32[field],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagWidth {
    U16,
    U32,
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
enum Layout {
    MapName,
    MapTag,
}

#[derive(Clone, Copy, Debug)]
struct MpConfig {
    layout: Layout,
    /// 仅测试派发用：产品机/parser 读的是 `TAG_BITS` / `TAG_WIDTH`。
    tag_width: TagWidth,
    allow_empty: bool,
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
struct MaybeDecodeParser<const TAG_BITS: u32> {
    state: ParserState,
    seen: [bool; FIELD_COUNT],
    id: Option<u64>,
    name: Option<String<Global>>,
    data: Option<Vec<u8>>,
}

impl<const TAG_BITS: u32> MaybeDecodeParser<TAG_BITS> {
    fn new_() -> Self {
        MaybeDecodeParser {
            state: ParserState::Start,
            seen: [false; FIELD_COUNT],
            id: None,
            name: None,
            data: None,
        }
    }

    fn start_(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin
    }

    fn match_key_(&self, key: FieldKey<'_>) -> Option<usize> {
        match key {
            FieldKey::Name(name) => FIELD_NAMES.iter().position(|candidate| *candidate == name),
            FieldKey::Tag(tag) => (0usize..FIELD_COUNT)
                .find(|field| tag_of_(tag_width_of_bits_(TAG_BITS), *field) == tag),
        }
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

struct MaybeEncodeGenerator<'v, const TAG_BITS: u32> {
    value: &'v MaybeSample,
    state: GenState,
    pending: Option<usize>,
}

impl<'v, const TAG_BITS: u32> MaybeEncodeGenerator<'v, TAG_BITS> {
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

    fn field_ref_(&self, field: usize) -> FieldRef {
        FieldRef {
            index: field,
            name: FIELD_NAMES[field],
            tag: tag_of_(tag_width_of_bits_(TAG_BITS), field),
        }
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
                    field: self.field_ref_(field),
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
// 两层之间的 trait（测试本地）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

trait ProbeDecodeParser {
    type Output;
    const TAG_WIDTH: TagWidth;

    fn start_(&self) -> DecodeAction;

    fn on_event_(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, MessageError>;

    fn finish_(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}

trait ProbeEncodeGenerator<'v> {
    const TAG_WIDTH: TagWidth;

    fn next_(&mut self) -> EncodeAction<'v>;

    fn ack_(&mut self, ack: EncodeAck);
}

impl<const TAG_BITS: u32> ProbeDecodeParser for MaybeDecodeParser<TAG_BITS> {
    type Output = MaybeSample;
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

impl<'v, const TAG_BITS: u32> ProbeEncodeGenerator<'v> for MaybeEncodeGenerator<'v, TAG_BITS> {
    const TAG_WIDTH: TagWidth = tag_width_of_bits_(TAG_BITS);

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
    EmptyNotAllowed,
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
            "MP map 产品机错误（{:?}），本次读取 {}，累计 {} 字节",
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
            "MP map 编码产品机错误（{:?}），本次写入 {}，累计 {} 字节",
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
// 解码 token 层：map header、字段 key、叶子 codec
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct TokenError {
    kind: ErrorKind,
    read: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MapHeaderStage {
    Tag,
    Len16,
    Len32,
}

struct MapHeaderDec {
    stage: MapHeaderStage,
    pos: usize,
    buf: [u8; 4usize],
}

impl MapHeaderDec {
    fn new_() -> Self {
        MapHeaderDec {
            stage: MapHeaderStage::Tag,
            pos: 0usize,
            buf: [0u8; 4usize],
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<HeaderStatus, TokenError> {
        let mut read = 0usize;
        loop {
            match self.stage {
                MapHeaderStage::Tag => {
                    let Some(&tag) = rx.get(read) else {
                        return Ok(HeaderStatus::Progress {
                            read,
                            needed: 1usize,
                        });
                    };
                    read += 1usize;
                    match tag {
                        0x80u8..=0x8fu8 => {
                            return Ok(HeaderStatus::Done {
                                read,
                                count: (tag & 0x0fu8) as usize,
                            });
                        }
                        0xdeu8 => self.stage = MapHeaderStage::Len16,
                        0xdfu8 => self.stage = MapHeaderStage::Len32,
                        _ => {
                            return Err(TokenError {
                                kind: ErrorKind::Mp(MpDecodeKind::InvalidTag),
                                read: read - 1usize,
                            });
                        }
                    }
                }
                MapHeaderStage::Len16 | MapHeaderStage::Len32 => {
                    let width = if self.stage == MapHeaderStage::Len16 {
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderStatus {
    Progress { read: usize, needed: usize },
    Done { read: usize, count: usize },
}

struct TagKeyDec {
    width: TagWidth,
    marker_done: bool,
    pos: usize,
    buf: [u8; 4usize],
}

impl TagKeyDec {
    fn new_(width: TagWidth) -> Self {
        TagKeyDec {
            width,
            marker_done: false,
            pos: 0usize,
            buf: [0u8; 4usize],
        }
    }

    fn expected_marker_(&self) -> u8 {
        match self.width {
            TagWidth::U16 => 0xcdu8,
            TagWidth::U32 => 0xceu8,
        }
    }

    fn width_bytes_(&self) -> usize {
        match self.width {
            TagWidth::U16 => 2usize,
            TagWidth::U32 => 4usize,
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TagStatus, TokenError> {
        let mut read = 0usize;
        if !self.marker_done {
            let Some(&marker) = rx.first() else {
                return Ok(TagStatus::Progress {
                    read: 0,
                    needed: 1usize,
                });
            };
            if marker != self.expected_marker_() {
                return Err(TokenError {
                    kind: ErrorKind::Mp(MpDecodeKind::InvalidTag),
                    read: 0usize,
                });
            }
            self.marker_done = true;
            read = 1usize;
        }
        let width = self.width_bytes_();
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码产品机
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    StructBegin,
    FieldKey,
    Value { kind: TokenKind },
    Done,
}

struct MpMapDecodeState {
    stage: Stage,
    header: MapHeaderDec,
    name_dec: Option<StrDecoder>,
    tag_dec: Option<TagKeyDec>,
    value_dec: Option<LeafDecoder>,
    total: usize,
    entries: usize,
    declared_count: Option<usize>,
}

struct MpMapDecoder<'a, P: ProbeDecodeParser> {
    parser: &'a mut P,
    state: &'a mut MpMapDecodeState,
    config: MpConfig,
}

impl<P: ProbeDecodeParser> MpMapDecoder<'_, P> {
    fn progress_(&mut self, read: usize, needed: usize) -> DecodeMachineStatus {
        self.state.total += read;
        DecodeMachineStatus::Progress { read, needed }
    }

    fn advance_(&mut self, event: TokenEvent<'_>, read: usize) -> Result<DecodeAction, ProbeError> {
        self.parser
            .on_event_(event)
            .map_err(|err| ProbeError::new_(ErrorKind::Message(err), read, self.state.total + read))
    }

    fn on_value_done_(&mut self, output: LeafOutput, read: usize) -> Result<(), ProbeError> {
        let Stage::Value { kind } = self.state.stage else {
            return Err(ProbeError::new_(
                ErrorKind::Message(MessageError::UnexpectedToken),
                read,
                self.state.total + read,
            ));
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

impl<P: ProbeDecodeParser> TrDecodeMachine for MpMapDecoder<'_, P> {
    type Error = ProbeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        loop {
            match self.state.stage {
                Stage::StructBegin => {
                    let status = self.state.header.feed_(&rx[read..]);
                    match status {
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
                            if count > FIELD_COUNT {
                                return Err(ProbeError::new_(
                                    ErrorKind::CountMismatch,
                                    read,
                                    self.state.total + read,
                                ));
                            }
                            if count == 0usize && !self.config.allow_empty {
                                return Err(ProbeError::new_(
                                    ErrorKind::EmptyNotAllowed,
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
                    match self.config.layout {
                        Layout::MapName => {
                            if self.state.name_dec.is_none() {
                                self.state.name_dec = Some(StrDecoder::new());
                            }
                            let status = {
                                let decoder = self.state.name_dec.as_mut().expect("name 存在");
                                decoder.machine().feed(&rx[read..])
                            };
                            match status {
                                Ok(DecodeMachineStatus::Progress {
                                    read: name_read,
                                    needed,
                                }) => {
                                    read += name_read;
                                    return Ok(self.progress_(read, needed));
                                }
                                Ok(DecodeMachineStatus::Success {
                                    read: name_read, ..
                                }) => {
                                    read += name_read;
                                    let decoder = self.state.name_dec.take().expect("name 存在");
                                    let name = match decoder.try_into_output() {
                                        Ok(name) => name,
                                        Err(decoder) => {
                                            self.state.name_dec = Some(decoder);
                                            return Err(ProbeError::new_(
                                                ErrorKind::Mp(MpDecodeKind::InvalidUtf8),
                                                read,
                                                self.state.total + read,
                                            ));
                                        }
                                    };
                                    self.state.entries += 1usize;
                                    let action = self.advance_(
                                        TokenEvent::FieldKey(FieldKey::Name(&name)),
                                        read,
                                    )?;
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
                                Err(err) => {
                                    let name_read = err.read();
                                    return Err(ProbeError::new_(
                                        ErrorKind::Mp(err.kind()),
                                        read + name_read,
                                        self.state.total + read + name_read,
                                    ));
                                }
                            }
                        }
                        Layout::MapTag => {
                            if self.state.tag_dec.is_none() {
                                self.state.tag_dec = Some(TagKeyDec::new_(P::TAG_WIDTH));
                            }
                            let status = {
                                let decoder = self.state.tag_dec.as_mut().expect("tag 存在");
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
                                    self.state.tag_dec = None;
                                    self.state.entries += 1usize;
                                    let action = self
                                        .advance_(TokenEvent::FieldKey(FieldKey::Tag(tag)), read)?;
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
                                Err(err) => {
                                    return Err(ProbeError::new_(
                                        err.kind,
                                        read + err.read,
                                        self.state.total + read + err.read,
                                    ));
                                }
                            }
                        }
                    }
                }
                Stage::Value { kind: _ } => {
                    if self.state.value_dec.is_none() {
                        let Stage::Value { kind } = self.state.stage else {
                            unreachable!();
                        };
                        self.state.value_dec = Some(LeafDecoder::new_for_(kind));
                    }
                    let status = {
                        let decoder = self.state.value_dec.as_mut().expect("value 存在");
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
                            let decoder = self.state.value_dec.take().expect("value 存在");
                            let output = match decoder.take_output_() {
                                Ok(output) => output,
                                Err(decoder) => {
                                    self.state.value_dec = Some(decoder);
                                    return Err(ProbeError::new_(
                                        ErrorKind::Mp(MpDecodeKind::InvalidTag),
                                        read,
                                        self.state.total + read,
                                    ));
                                }
                            };
                            self.on_value_done_(output, read)?;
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

struct MaybeSampleDecoder<const TAG_BITS: u32> {
    parser: MaybeDecodeParser<TAG_BITS>,
    state: MpMapDecodeState,
    config: MpConfig,
}

impl<const TAG_BITS: u32> MaybeSampleDecoder<TAG_BITS> {
    fn new_(config: MpConfig) -> Self {
        let parser = MaybeDecodeParser::<TAG_BITS>::new_();
        assert_eq!(
            ProbeDecodeParser::start_(&parser),
            DecodeAction::NeedStructBegin
        );
        MaybeSampleDecoder {
            parser,
            state: MpMapDecodeState {
                stage: Stage::StructBegin,
                header: MapHeaderDec::new_(),
                name_dec: None,
                tag_dec: None,
                value_dec: None,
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
    type Machine<'a> = MpMapDecoder<'a, MaybeDecodeParser<TAG_BITS>>;
    type Output = MaybeSample;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpMapDecoder {
            parser: &mut self.parser,
            state: &mut self.state,
            config: self.config,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state.stage != Stage::Done {
            return Err(self);
        }
        let MaybeSampleDecoder {
            parser,
            state,
            config,
        } = self;
        match ProbeDecodeParser::finish_(parser) {
            Ok(sample) => Ok(sample),
            Err(parser) => Err(MaybeSampleDecoder {
                parser,
                state,
                config,
            }),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码 token 层：map header、字段 key、叶子 codec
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

fn tag_key_bytes_(tag: u32, width: TagWidth) -> ([u8; 5usize], usize) {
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
}

impl<'v> LeafEncoder<'v> {
    fn new_(value: ValueRef<'v>) -> Self {
        match value {
            ValueRef::U64(value) => LeafEncoder::U64(U64Encoder::new(value)),
            ValueRef::String(value) => LeafEncoder::Str(StrEncoder::new(value)),
            ValueRef::Bytes(value) => LeafEncoder::Bytes(BytesEncoder::new(value)),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldStage {
    Key,
    Value,
}

struct FieldWriter<'v> {
    layout: Layout,
    field: FieldRef,
    value: ValueRef<'v>,
    tag_width: TagWidth,
    stage: FieldStage,
    name: Option<StrEncoder<'static>>,
    key: Option<BytesWriter>,
    leaf: Option<LeafEncoder<'v>>,
}

impl<'v> FieldWriter<'v> {
    fn new_(layout: Layout, field: FieldRef, value: ValueRef<'v>, tag_width: TagWidth) -> Self {
        FieldWriter {
            layout,
            field,
            value,
            tag_width,
            stage: FieldStage::Key,
            name: None,
            key: None,
            leaf: None,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, WriterError> {
        let mut written = 0usize;
        loop {
            match self.stage {
                FieldStage::Key => match self.layout {
                    Layout::MapName => {
                        if self.name.is_none() {
                            self.name = Some(StrEncoder::new(self.field.name));
                        }
                        let status = {
                            let name = self.name.as_mut().expect("name 存在");
                            name.machine().feed(&mut tx[written..])
                        };
                        match status {
                            Ok(EncodeMachineStatus::Progress {
                                written: name_written,
                                needed,
                            }) => {
                                written += name_written;
                                return Ok(EncodeTokenStatus::Progress { written, needed });
                            }
                            Ok(EncodeMachineStatus::Success {
                                written: name_written,
                                ..
                            }) => {
                                written += name_written;
                                self.stage = FieldStage::Value;
                            }
                            Err(err) => {
                                return Err(WriterError {
                                    kind: err.kind(),
                                    written: written + err.written(),
                                });
                            }
                        }
                    }
                    Layout::MapTag => {
                        if self.key.is_none() {
                            let (bytes, len) = tag_key_bytes_(self.field.tag, self.tag_width);
                            self.key = Some(BytesWriter::new_(bytes, len));
                        }
                        let status = {
                            let key = self.key.as_mut().expect("key 存在");
                            key.feed_(&mut tx[written..])
                        };
                        match status {
                            EncodeTokenStatus::Progress {
                                written: key_written,
                                needed,
                            } => {
                                written += key_written;
                                return Ok(EncodeTokenStatus::Progress { written, needed });
                            }
                            EncodeTokenStatus::Done {
                                written: key_written,
                            } => {
                                written += key_written;
                                self.stage = FieldStage::Value;
                            }
                        }
                    }
                },
                FieldStage::Value => {
                    if self.leaf.is_none() {
                        self.leaf = Some(LeafEncoder::new_(self.value));
                    }
                    let status = {
                        let leaf = self.leaf.as_mut().expect("leaf 存在");
                        leaf.feed_(&mut tx[written..])
                    };
                    match status {
                        Ok(EncodeMachineStatus::Progress {
                            written: leaf_written,
                            needed,
                        }) => {
                            written += leaf_written;
                            return Ok(EncodeTokenStatus::Progress { written, needed });
                        }
                        Ok(EncodeMachineStatus::Success {
                            written: leaf_written,
                            ..
                        }) => {
                            written += leaf_written;
                            return Ok(EncodeTokenStatus::Done { written });
                        }
                        Err(err) => {
                            return Err(WriterError {
                                kind: err.kind(),
                                written: written + err.written(),
                            });
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum MpMapTokenWriter<'v> {
    Bytes(BytesWriter),
    Field(FieldWriter<'v>),
    Noop,
}

impl<'v> MpMapTokenWriter<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, WriterError> {
        match self {
            MpMapTokenWriter::Bytes(writer) => Ok(writer.feed_(tx)),
            MpMapTokenWriter::Field(writer) => writer.feed_(tx),
            MpMapTokenWriter::Noop => Ok(EncodeTokenStatus::Done { written: 0usize }),
        }
    }
}

struct MpMapEncodeState<'v> {
    active: Option<(MpMapTokenWriter<'v>, EncodeAck)>,
    total: usize,
}

struct MpMapEncoder<'a, 'v, G: ProbeEncodeGenerator<'v>> {
    generator: &'a mut G,
    state: &'a mut MpMapEncodeState<'v>,
    config: MpConfig,
}

fn make_writer_<'v, G: ProbeEncodeGenerator<'v>>(
    action: EncodeAction<'v>,
    config: MpConfig,
) -> (MpMapTokenWriter<'v>, EncodeAck) {
    match action {
        EncodeAction::WriteStructBegin { count } => {
            let (bytes, len) = map_header_(count);
            (
                MpMapTokenWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::StructBegin,
            )
        }
        EncodeAction::WriteField {
            field,
            kind: _,
            value,
        } => (
            MpMapTokenWriter::Field(FieldWriter::new_(config.layout, field, value, G::TAG_WIDTH)),
            EncodeAck::Field,
        ),
        EncodeAction::WriteStructEnd => (MpMapTokenWriter::Noop, EncodeAck::StructEnd),
        EncodeAction::Done => unreachable!("Done 不创建 writer"),
    }
}

impl<'v, G: ProbeEncodeGenerator<'v>> TrEncodeMachine for MpMapEncoder<'_, 'v, G> {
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
                    let (writer, ack) = make_writer_::<G>(action, self.config);
                    self.state.active = Some((writer, ack));
                }
            }
        }
    }
}

struct MaybeSampleEncoder<'v, const TAG_BITS: u32> {
    generator: MaybeEncodeGenerator<'v, TAG_BITS>,
    state: MpMapEncodeState<'v>,
    config: MpConfig,
}

impl<'v, const TAG_BITS: u32> MaybeSampleEncoder<'v, TAG_BITS> {
    fn new_(value: &'v MaybeSample, config: MpConfig) -> Self {
        MaybeSampleEncoder {
            generator: MaybeEncodeGenerator::<TAG_BITS>::new_(value),
            state: MpMapEncodeState {
                active: None,
                total: 0usize,
            },
            config,
        }
    }
}

impl<'v, const TAG_BITS: u32> TrEncoder<MaybeSample> for MaybeSampleEncoder<'v, TAG_BITS> {
    type Error = EncodeProbeError;
    type Machine<'a>
        = MpMapEncoder<'a, 'v, MaybeEncodeGenerator<'v, TAG_BITS>>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpMapEncoder {
            generator: &mut self.generator,
            state: &mut self.state,
            config: self.config,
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

fn decode_sync_bytes_(bytes: &[u8], config: MpConfig) -> Result<MaybeSample, ProbeError> {
    match config.tag_width {
        TagWidth::U16 => decode_sync_bytes_w_::<16u32>(bytes, config),
        TagWidth::U32 => decode_sync_bytes_w_::<32u32>(bytes, config),
    }
}

fn decode_sync_bytes_w_<const TAG_BITS: u32>(
    bytes: &[u8],
    config: MpConfig,
) -> Result<MaybeSample, ProbeError> {
    let mut reader = std::io::BufReader::with_capacity(1usize, bytes);
    match decode_sync_(MaybeSampleDecoder::<TAG_BITS>::new_(config), &mut reader) {
        Ok(sample) => Ok(sample),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("同步解码出现设备/契约错误：{other:?}"),
    }
}

fn decode_async_bytes_(bytes: &[u8], config: MpConfig) -> Result<MaybeSample, ProbeError> {
    match config.tag_width {
        TagWidth::U16 => decode_async_bytes_w_::<16u32>(bytes, config),
        TagWidth::U32 => decode_async_bytes_w_::<32u32>(bytes, config),
    }
}

fn decode_async_bytes_w_<const TAG_BITS: u32>(
    bytes: &[u8],
    config: MpConfig,
) -> Result<MaybeSample, ProbeError> {
    let mut reader = SliceBuffRead::new(bytes);
    match block_on_(decode_async_(
        MaybeSampleDecoder::<TAG_BITS>::new_(config),
        &mut reader,
        NonCancellableToken::new(),
    )) {
        Ok(sample) => Ok(sample),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("异步解码出现设备/契约错误：{other:?}"),
    }
}

fn encode_sync_bytes_(sample: &MaybeSample, config: MpConfig) -> Vec<u8> {
    match config.tag_width {
        TagWidth::U16 => encode_sync_bytes_w_::<16u32>(sample, config),
        TagWidth::U32 => encode_sync_bytes_w_::<32u32>(sample, config),
    }
}

fn encode_sync_bytes_w_<const TAG_BITS: u32>(sample: &MaybeSample, config: MpConfig) -> Vec<u8> {
    let mut encoder = MaybeSampleEncoder::<TAG_BITS>::new_(sample, config);
    let mut out = Vec::new();
    encode_sync_(&mut encoder, &mut out).unwrap_or_else(|err| panic!("同步编码失败：{err}"));
    out
}

fn encode_async_bytes_(sample: &MaybeSample, config: MpConfig) -> Vec<u8> {
    match config.tag_width {
        TagWidth::U16 => encode_async_bytes_w_::<16u32>(sample, config),
        TagWidth::U32 => encode_async_bytes_w_::<32u32>(sample, config),
    }
}

fn encode_async_bytes_w_<const TAG_BITS: u32>(sample: &MaybeSample, config: MpConfig) -> Vec<u8> {
    let mut encoder = MaybeSampleEncoder::<TAG_BITS>::new_(sample, config);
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

fn map_name_config_() -> MpConfig {
    MpConfig {
        layout: Layout::MapName,
        tag_width: TagWidth::U32,
        allow_empty: true,
    }
}

fn map_tag_config_(tag_width: TagWidth) -> MpConfig {
    MpConfig {
        layout: Layout::MapTag,
        tag_width,
        allow_empty: true,
    }
}

fn map_name_full_bytes_() -> Vec<u8> {
    let mut bytes = vec![0x83u8];
    bytes.extend_from_slice(&[0xa2u8, b'i', b'd', 0x2au8]);
    bytes.extend_from_slice(&[0xa4u8, b'n', b'a', b'm', b'e', 0xa2u8, b'h', b'i']);
    bytes.extend_from_slice(&[0xa4u8, b'd', b'a', b't', b'a', 0xc4u8, 0x03u8, 1, 2, 3]);
    bytes
}

fn map_name_partial_bytes_() -> Vec<u8> {
    let mut bytes = vec![0x82u8];
    bytes.extend_from_slice(&[0xa2u8, b'i', b'd', 0x2au8]);
    bytes.extend_from_slice(&[0xa4u8, b'd', b'a', b't', b'a', 0xc4u8, 0x03u8, 1, 2, 3]);
    bytes
}

fn map_tag_partial_bytes_(width: TagWidth) -> Vec<u8> {
    let mut bytes = vec![0x82u8];
    match width {
        TagWidth::U16 => {
            bytes.push(0xcdu8);
            bytes.extend_from_slice(&(TAG16[0] as u16).to_be_bytes());
            bytes.push(0x2au8);
            bytes.push(0xcdu8);
            bytes.extend_from_slice(&(TAG16[2] as u16).to_be_bytes());
        }
        TagWidth::U32 => {
            bytes.push(0xceu8);
            bytes.extend_from_slice(&TAG32[0].to_be_bytes());
            bytes.push(0x2au8);
            bytes.push(0xceu8);
            bytes.extend_from_slice(&TAG32[2].to_be_bytes());
        }
    }
    bytes.extend_from_slice(&[0xc4u8, 0x03u8, 1, 2, 3]);
    bytes
}

/// 验证 MapName 空对象与完整对象的 1 字节同步/异步解码。
/// Verify empty and full MapName decoding under 1-byte sync/async drivers.
///
/// - 测试目标 / Goal：map header 与 str 字段名由图索层解码。
///   / The map header and str field names are decoded by the token layer.
/// - 测试手段 / Method：解码 `0x80` 与完整 `{id,name,data}` MP 对象。
///   / Decode `0x80` and the full `{id,name,data}` MP object.
/// - 判定标准 / Criteria：空对象全 None；完整对象等于原值；两侧一致。
///   / Empty → all `None`; full → original; both drivers agree.
#[test]
fn decode_mp_map_name_sync_async_1byte_() {
    let config = map_name_config_();
    assert_eq!(
        decode_sync_bytes_(&[0x80u8], config).expect("同步空 map"),
        MaybeSample::empty_()
    );
    assert_eq!(
        decode_async_bytes_(&[0x80u8], config).expect("异步空 map"),
        MaybeSample::empty_()
    );

    let bytes = map_name_full_bytes_();
    assert_eq!(
        decode_sync_bytes_(&bytes, config).expect("同步完整 map"),
        full_sample_()
    );
    assert_eq!(
        decode_async_bytes_(&bytes, config).expect("异步完整 map"),
        full_sample_()
    );
    assert_eq!(
        decode_sync_bytes_(&map_name_partial_bytes_(), config).expect("同步部分 map"),
        partial_sample_()
    );
}

/// 验证 MapName 编码的 header、字段名与值，并解码回读。
/// Verify MapName encoding writes header/names/values and round-trips.
///
/// - 测试目标 / Goal：present 扫描跳过 None，map count 等于实际字段数。
///   / Present scan skips `None`; map count equals the actual field count.
/// - 测试手段 / Method：编码完整、部分、空样例，比较同步/异步字节并回读。
///   / Encode full/partial/empty samples, compare bytes and decode back.
/// - 判定标准 / Criteria：字节等于预期 MP；回读结果等于原值。
///   / Bytes equal expected MP; decoded values equal the original.
#[test]
fn encode_mp_map_name_sync_async_1byte_() {
    let config = map_name_config_();
    let full = full_sample_();
    let full_bytes = map_name_full_bytes_();
    assert_eq!(encode_sync_bytes_(&full, config), full_bytes);
    assert_eq!(encode_async_bytes_(&full, config), full_bytes);
    assert_eq!(
        decode_sync_bytes_(&full_bytes, config).expect("完整往返"),
        full
    );

    let partial = partial_sample_();
    let partial_bytes = map_name_partial_bytes_();
    assert_eq!(encode_sync_bytes_(&partial, config), partial_bytes);
    assert_eq!(encode_async_bytes_(&partial, config), partial_bytes);
    assert_eq!(
        decode_sync_bytes_(&partial_bytes, config).expect("部分往返"),
        partial
    );
    assert_eq!(encode_sync_bytes_(&MaybeSample::empty_(), config), [0x80u8]);
}

/// 验证 MapTag u16 的 key 宽度、同步/异步解码与编码往返。
/// Verify u16 MapTag key width, sync/async decoding, and encode round-trip.
///
/// - 测试目标 / Goal：wire key 固定为 `0xcd + 2 bytes`，parser 用 TAG16 匹配。
///   / Wire keys are fixed `0xcd + 2 bytes`; the parser matches TAG16.
/// - 测试手段 / Method：解码/编码部分样例，比较字节并回读。
///   / Decode/encode the partial sample, compare bytes, decode back.
/// - 判定标准 / Criteria：字节等于预期；回读等于部分样例；两侧一致。
///   / Bytes equal expected; decoded value equals the partial sample; drivers agree.
#[test]
fn mp_map_tag_u16_sync_async_1byte_() {
    let config = map_tag_config_(TagWidth::U16);
    let bytes = map_tag_partial_bytes_(TagWidth::U16);
    assert_eq!(
        decode_sync_bytes_(&bytes, config).expect("同步 u16"),
        partial_sample_()
    );
    assert_eq!(
        decode_async_bytes_(&bytes, config).expect("异步 u16"),
        partial_sample_()
    );
    assert_eq!(encode_sync_bytes_(&partial_sample_(), config), bytes);
    assert_eq!(encode_async_bytes_(&partial_sample_(), config), bytes);
    assert_eq!(
        decode_sync_bytes_(&encode_async_bytes_(&partial_sample_(), config), config)
            .expect("u16 往返"),
        partial_sample_()
    );
}

/// 验证 MapTag u32 的 key 宽度与同步/异步往返。
/// Verify u32 MapTag key width and sync/async round-trip.
///
/// - 测试目标 / Goal：wire key 固定为 `0xce + 4 bytes`，parser 用 TAG32 匹配。
///   / Wire keys are fixed `0xce + 4 bytes`; the parser matches TAG32.
/// - 测试手段 / Method：解码/编码部分样例，比较字节并回读。
///   / Decode/encode the partial sample, compare bytes, decode back.
/// - 判定标准 / Criteria：字节等于预期；回读等于部分样例；两侧一致。
///   / Bytes equal expected; decoded value equals the partial sample; drivers agree.
#[test]
fn mp_map_tag_u32_sync_async_1byte_() {
    let config = map_tag_config_(TagWidth::U32);
    let bytes = map_tag_partial_bytes_(TagWidth::U32);
    assert_eq!(
        decode_sync_bytes_(&bytes, config).expect("同步 u32"),
        partial_sample_()
    );
    assert_eq!(
        decode_async_bytes_(&bytes, config).expect("异步 u32"),
        partial_sample_()
    );
    assert_eq!(encode_sync_bytes_(&partial_sample_(), config), bytes);
    assert_eq!(encode_async_bytes_(&partial_sample_(), config), bytes);
    assert_eq!(
        decode_sync_bytes_(&encode_async_bytes_(&partial_sample_(), config), config)
            .expect("u32 往返"),
        partial_sample_()
    );
}

/// 验证 tag 宽度不匹配与 count/allow_empty 的错误路径。
/// Verify tag-width mismatch and count/allow-empty error paths.
///
/// - 测试目标 / Goal：u16 字节流不能被 u32 parser 静默读成别的 tag；count
///   超过字段数、空 map 被禁止时都要报错。
///   / A u16 stream is not silently misread by a u32 parser; count overflow and
///   forbidden empty maps fail.
/// - 测试手段 / Method：用 u32 config 解 u16 字节；解 `0x84`；用
///   `allow_empty=false` 解 `0x80`。
///   / Decode u16 bytes with u32 config; decode `0x84`; decode `0x80` with
///   `allow_empty=false`.
/// - 判定标准 / Criteria：错误分别是 `InvalidTag`、`CountMismatch`、
///   `EmptyNotAllowed`。
///   / Errors are `InvalidTag`, `CountMismatch`, `EmptyNotAllowed`.
#[test]
fn mp_map_error_paths_() {
    let u16_bytes = map_tag_partial_bytes_(TagWidth::U16);
    let mismatch = decode_sync_bytes_(&u16_bytes, map_tag_config_(TagWidth::U32))
        .expect_err("宽度不匹配必须失败");
    assert_eq!(mismatch.kind, ErrorKind::Mp(MpDecodeKind::InvalidTag));

    let over = decode_sync_bytes_(&[0x84u8], map_name_config_()).expect_err("count 超限");
    assert_eq!(over.kind, ErrorKind::CountMismatch);

    let mut no_empty = map_name_config_();
    no_empty.allow_empty = false;
    let empty = decode_sync_bytes_(&[0x80u8], no_empty).expect_err("空 map 被禁止");
    assert_eq!(empty.kind, ErrorKind::EmptyNotAllowed);

    let unknown_tag = [0x81u8, 0xcdu8, 0xffu8, 0xffu8, 0x01u8];
    let unknown =
        decode_sync_bytes_(&unknown_tag, map_tag_config_(TagWidth::U16)).expect_err("未知 tag");
    assert_eq!(unknown.kind, ErrorKind::Message(MessageError::UnknownField));
}

/// 验证 MapName 的未知字段与重复字段仍是语义错误。
/// Verify unknown and duplicate MapName keys remain semantic errors.
///
/// - 测试目标 / Goal：token 层把字段名交给 parser，parser 负责 key 语义。
///   / The token layer passes names to the parser, which owns key semantics.
/// - 测试手段 / Method：解码 `[0x81, "z", 1]` 与重复 `id` 的 map。
///   / Decode `[0x81, "z", 1]` and a map with duplicated `id`.
/// - 判定标准 / Criteria：错误分别是 `UnknownField` / `DuplicateField`。
///   / Errors are `UnknownField` / `DuplicateField`.
#[test]
fn mp_map_name_unknown_duplicate_() {
    let unknown = decode_sync_bytes_(&[0x81u8, 0xa1u8, b'z', 0x01u8], map_name_config_())
        .expect_err("未知字段");
    assert_eq!(unknown.kind, ErrorKind::Message(MessageError::UnknownField));

    let duplicate = decode_sync_bytes_(
        &[
            0x82u8, 0xa2u8, b'i', b'd', 0x01u8, 0xa2u8, b'i', b'd', 0x02u8,
        ],
        map_name_config_(),
    )
    .expect_err("重复字段");
    assert_eq!(
        duplicate.kind,
        ErrorKind::Message(MessageError::DuplicateField)
    );
}
