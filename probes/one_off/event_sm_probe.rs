//! 事件级双层状态机探针。
//!
//! 目标：验证“复合类型 parser（Sample 专属、只吃/吐语义原语）”和“字节/token
//! 层（格式相关、吃字节窗口）”拼成的产品机，能用同一个状态机服务不同窗口来源。
//!
//! 这里用一个人造格式（`0x01` struct begin + count、`0x02` field name、
//! `0x03` u64、`0x04` str、`0x05` bytes、`0x06` struct end），不依赖任何外部
//! crate。
//!
//! 编译：rustc --edition 2024 event_sm_probe.rs -o out/event_sm_probe

use std::collections::VecDeque;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 人造格式常量
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

const TAG_STRUCT_BEGIN: u8 = 0x01;
const TAG_FIELD_NAME: u8 = 0x02;
const TAG_U64: u8 = 0x03;
const TAG_STR: u8 = 0x04;
const TAG_BYTES: u8 = 0x05;
const TAG_STRUCT_END: u8 = 0x06;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 原语：事件与动作
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    U64,
    String,
    Bytes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DecodeEvent {
    StructBegin { fields: usize },
    U64(u64),
    String(String),
    Bytes(Vec<u8>),
    StructEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeAction {
    NeedStructBegin { fields: usize },
    NeedField {
        index: usize,
        name: &'static str,
        kind: TokenKind,
    },
    NeedStructEnd,
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EncodeAction<'v> {
    WriteStructBegin { fields: usize },
    WriteFieldName { name: &'static str },
    WriteU64(u64),
    WriteString(&'v str),
    WriteBytes(&'v [u8]),
    WriteStructEnd,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeAck {
    StructBegin,
    FieldName,
    Value,
    StructEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageError {
    FieldCount,
    UnexpectedToken,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 错误与状态
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorKind {
    BadTag(u8),
    NameMismatch,
    Utf8,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeMachineStatus {
    Progress { read: usize, needed: usize },
    Success { read: usize, sum: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeMachineStatus {
    Progress { written: usize, needed: usize },
    Success { written: usize, sum: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Sample {
    id: u64,
    name: String,
    data: Vec<u8>,
}

const FIELD_NAMES: [&str; 3] = ["id", "name", "data"];

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：Sample 的解码 parser
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeState {
    Start,
    Field(usize),
    End,
    Done,
}

struct SampleDecodeParser {
    state: DecodeState,
    id: Option<u64>,
    name: Option<String>,
    data: Option<Vec<u8>>,
}

impl SampleDecodeParser {
    fn new_() -> Self {
        SampleDecodeParser {
            state: DecodeState::Start,
            id: None,
            name: None,
            data: None,
        }
    }

    fn start_(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin { fields: 3 }
    }

    fn on_event_(&mut self, event: DecodeEvent) -> Result<DecodeAction, MessageError> {
        match (self.state, event) {
            (DecodeState::Start, DecodeEvent::StructBegin { fields }) => {
                if fields != 3usize {
                    return Err(MessageError::FieldCount);
                }
                self.state = DecodeState::Field(0);
                Ok(DecodeAction::NeedField {
                    index: 0,
                    name: FIELD_NAMES[0],
                    kind: TokenKind::U64,
                })
            }
            (DecodeState::Field(0), DecodeEvent::U64(value)) => {
                self.id = Some(value);
                self.state = DecodeState::Field(1);
                Ok(DecodeAction::NeedField {
                    index: 1,
                    name: FIELD_NAMES[1],
                    kind: TokenKind::String,
                })
            }
            (DecodeState::Field(1), DecodeEvent::String(value)) => {
                self.name = Some(value);
                self.state = DecodeState::Field(2);
                Ok(DecodeAction::NeedField {
                    index: 2,
                    name: FIELD_NAMES[2],
                    kind: TokenKind::Bytes,
                })
            }
            (DecodeState::Field(2), DecodeEvent::Bytes(value)) => {
                self.data = Some(value);
                self.state = DecodeState::End;
                Ok(DecodeAction::NeedStructEnd)
            }
            (DecodeState::End, DecodeEvent::StructEnd) => {
                self.state = DecodeState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(MessageError::UnexpectedToken),
        }
    }

    fn finish_(self) -> Result<Sample, Self> {
        if self.state != DecodeState::Done
            || self.id.is_none()
            || self.name.is_none()
            || self.data.is_none()
        {
            return Err(self);
        }
        Ok(Sample {
            id: self.id.expect("id 槽已检查"),
            name: self.name.expect("name 槽已检查"),
            data: self.data.expect("data 槽已检查"),
        })
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 复合层：Sample 的编码 parser
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeState {
    Start,
    FieldName(usize),
    Value(usize),
    End,
    Done,
}

struct SampleEncodeParser<'v> {
    value: &'v Sample,
    state: EncodeState,
}

impl<'v> SampleEncodeParser<'v> {
    fn new_(value: &'v Sample) -> Self {
        SampleEncodeParser {
            value,
            state: EncodeState::Start,
        }
    }

    fn next_(&self) -> EncodeAction<'v> {
        match self.state {
            EncodeState::Start => EncodeAction::WriteStructBegin { fields: 3 },
            EncodeState::FieldName(index) => EncodeAction::WriteFieldName {
                name: FIELD_NAMES[index],
            },
            EncodeState::Value(0usize) => EncodeAction::WriteU64(self.value.id),
            EncodeState::Value(1usize) => EncodeAction::WriteString(self.value.name.as_str()),
            EncodeState::Value(2usize) => EncodeAction::WriteBytes(self.value.data.as_slice()),
            EncodeState::Value(_) => unreachable!(),
            EncodeState::End => EncodeAction::WriteStructEnd,
            EncodeState::Done => EncodeAction::Done,
        }
    }

    fn ack_(&mut self, ack: EncodeAck) {
        match (self.state, ack) {
            (EncodeState::Start, EncodeAck::StructBegin) => {
                self.state = EncodeState::FieldName(0);
            }
            (EncodeState::FieldName(index), EncodeAck::FieldName) => {
                self.state = EncodeState::Value(index);
            }
            (EncodeState::Value(index), EncodeAck::Value) => {
                self.state = if index + 1usize < 3usize {
                    EncodeState::FieldName(index + 1usize)
                } else {
                    EncodeState::End
                };
            }
            (EncodeState::End, EncodeAck::StructEnd) => {
                self.state = EncodeState::Done;
            }
            _ => panic!("非法 ack：state={:?} ack={:?}", self.state, ack),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 字节/token 层：解码 token 机器
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenValue {
    StructBegin { fields: usize },
    U64(u64),
    Raw(Vec<u8>),
    StructEnd,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenStatus {
    Progress { read: usize, needed: usize },
    Done { read: usize, value: TokenValue },
}

struct StructBeginDec {
    tag_done: bool,
    count: Option<u8>,
}

impl StructBeginDec {
    fn new_() -> Self {
        StructBeginDec {
            tag_done: false,
            count: None,
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TokenStatus, ProbeError> {
        let mut read = 0usize;
        if !self.tag_done {
            let Some(&tag) = rx.first() else {
                return Ok(TokenStatus::Progress { read: 0, needed: 1 });
            };
            if tag != TAG_STRUCT_BEGIN {
                return Err(ProbeError::new_(ErrorKind::BadTag(tag), 0, 0));
            }
            self.tag_done = true;
            read = 1;
        }
        let Some(&count) = rx.get(read) else {
            return Ok(TokenStatus::Progress { read, needed: 1 });
        };
        self.count = Some(count);
        read += 1;
        Ok(TokenStatus::Done {
            read,
            value: TokenValue::StructBegin {
                fields: count as usize,
            },
        })
    }
}

struct U64Dec {
    tag_done: bool,
    pos: usize,
    buf: [u8; 8usize],
}

impl U64Dec {
    fn new_() -> Self {
        U64Dec {
            tag_done: false,
            pos: 0,
            buf: [0u8; 8usize],
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TokenStatus, ProbeError> {
        let mut read = 0usize;
        if !self.tag_done {
            let Some(&tag) = rx.first() else {
                return Ok(TokenStatus::Progress { read: 0, needed: 1 });
            };
            if tag != TAG_U64 {
                return Err(ProbeError::new_(ErrorKind::BadTag(tag), 0, 0));
            }
            self.tag_done = true;
            read = 1;
        }
        while read < rx.len() && self.pos < 8usize {
            self.buf[self.pos] = rx[read];
            self.pos += 1;
            read += 1;
        }
        if self.pos == 8usize {
            Ok(TokenStatus::Done {
                read,
                value: TokenValue::U64(u64::from_be_bytes(self.buf)),
            })
        } else {
            Ok(TokenStatus::Progress {
                read,
                needed: 8usize - self.pos,
            })
        }
    }
}

struct RawDec {
    expected_tag: u8,
    tag_done: bool,
    len: Option<usize>,
    buf: Vec<u8>,
}

impl RawDec {
    fn new_(expected_tag: u8) -> Self {
        RawDec {
            expected_tag,
            tag_done: false,
            len: None,
            buf: Vec::new(),
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TokenStatus, ProbeError> {
        let mut read = 0usize;
        if !self.tag_done {
            let Some(&tag) = rx.first() else {
                return Ok(TokenStatus::Progress { read: 0, needed: 1 });
            };
            if tag != self.expected_tag {
                return Err(ProbeError::new_(ErrorKind::BadTag(tag), 0, 0));
            }
            self.tag_done = true;
            read = 1;
        }
        if self.len.is_none() {
            let Some(&len) = rx.get(read) else {
                return Ok(TokenStatus::Progress { read, needed: 1 });
            };
            self.len = Some(len as usize);
            read += 1;
        }
        let len = self.len.expect("len 已读取");
        while read < rx.len() && self.buf.len() < len {
            self.buf.push(rx[read]);
            read += 1;
        }
        if self.buf.len() == len {
            Ok(TokenStatus::Done {
                read,
                value: TokenValue::Raw(core::mem::take(&mut self.buf)),
            })
        } else {
            Ok(TokenStatus::Progress {
                read,
                needed: len - self.buf.len(),
            })
        }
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
            return Ok(TokenStatus::Progress { read: 0, needed: 1 });
        };
        if tag != TAG_STRUCT_END {
            return Err(ProbeError::new_(ErrorKind::BadTag(tag), 0, 0));
        }
        self.tag_done = true;
        Ok(TokenStatus::Done {
            read: 1,
            value: TokenValue::StructEnd,
        })
    }
}

enum ToyDecoder {
    StructBegin(StructBeginDec),
    U64(U64Dec),
    Raw(RawDec),
    StructEnd(StructEndDec),
}

impl ToyDecoder {
    fn feed_(&mut self, rx: &[u8]) -> Result<TokenStatus, ProbeError> {
        match self {
            ToyDecoder::StructBegin(decoder) => decoder.feed_(rx),
            ToyDecoder::U64(decoder) => decoder.feed_(rx),
            ToyDecoder::Raw(decoder) => decoder.feed_(rx),
            ToyDecoder::StructEnd(decoder) => decoder.feed_(rx),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 产品机：解码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeStep {
    StructBegin,
    FieldName {
        expected: &'static str,
        kind: TokenKind,
    },
    Value {
        kind: TokenKind,
    },
    StructEnd,
    Done,
}

struct ToyMessageDecoder {
    parser: SampleDecodeParser,
    named: bool,
    step: DecodeStep,
    active: Option<ToyDecoder>,
    total: usize,
}

impl ToyMessageDecoder {
    fn new_(named: bool) -> Self {
        let parser = SampleDecodeParser::new_();
        let step = step_from_action_(parser.start_(), named);
        ToyMessageDecoder {
            parser,
            named,
            step,
            active: None,
            total: 0,
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, ProbeError> {
        let mut read = 0usize;
        loop {
            if let Some(active) = self.active.as_mut() {
                match active.feed_(&rx[read..]) {
                    Ok(TokenStatus::Progress { read: r, needed }) => {
                        read += r;
                        self.total += read;
                        return Ok(DecodeMachineStatus::Progress { read, needed });
                    }
                    Ok(TokenStatus::Done { read: r, value }) => {
                        read += r;
                        self.active = None;
                        match self.step {
                            DecodeStep::StructBegin => {
                                let TokenValue::StructBegin { fields } = value else {
                                    unreachable!("struct begin token 类型错误");
                                };
                                self.advance_(DecodeEvent::StructBegin { fields }, read)?;
                            }
                            DecodeStep::FieldName { expected, kind } => {
                                let TokenValue::Raw(bytes) = value else {
                                    unreachable!("field name token 类型错误");
                                };
                                if bytes != expected.as_bytes() {
                                    return Err(ProbeError::new_(
                                        ErrorKind::NameMismatch,
                                        read,
                                        self.total + read,
                                    ));
                                }
                                self.step = DecodeStep::Value { kind };
                            }
                            DecodeStep::Value { kind } => {
                                let event = match kind {
                                    TokenKind::U64 => {
                                        let TokenValue::U64(value) = value else {
                                            unreachable!("u64 token 类型错误");
                                        };
                                        DecodeEvent::U64(value)
                                    }
                                    TokenKind::String => {
                                        let TokenValue::Raw(bytes) = value else {
                                            unreachable!("string token 类型错误");
                                        };
                                        let text = String::from_utf8(bytes).map_err(|_| {
                                            ProbeError::new_(
                                                ErrorKind::Utf8,
                                                read,
                                                self.total + read,
                                            )
                                        })?;
                                        DecodeEvent::String(text)
                                    }
                                    TokenKind::Bytes => {
                                        let TokenValue::Raw(bytes) = value else {
                                            unreachable!("bytes token 类型错误");
                                        };
                                        DecodeEvent::Bytes(bytes)
                                    }
                                };
                                self.advance_(event, read)?;
                            }
                            DecodeStep::StructEnd => {
                                let TokenValue::StructEnd = value else {
                                    unreachable!("struct end token 类型错误");
                                };
                                self.advance_(DecodeEvent::StructEnd, read)?;
                            }
                            DecodeStep::Done => unreachable!("Done 时不应有 active"),
                        }
                    }
                    Err(err) => {
                        return Err(err.rebase_(read, self.total + read));
                    }
                }
            } else {
                if self.step == DecodeStep::Done {
                    self.total += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.total,
                    });
                }
                self.active = Some(self.make_decoder_());
            }
        }
    }

    fn advance_(&mut self, event: DecodeEvent, read: usize) -> Result<(), ProbeError> {
        match self.parser.on_event_(event) {
            Ok(action) => {
                self.step = step_from_action_(action, self.named);
                Ok(())
            }
            Err(err) => Err(ProbeError::new_(
                ErrorKind::Message(err),
                read,
                self.total + read,
            )),
        }
    }

    fn make_decoder_(&self) -> ToyDecoder {
        match self.step {
            DecodeStep::StructBegin => ToyDecoder::StructBegin(StructBeginDec::new_()),
            DecodeStep::FieldName { .. } => ToyDecoder::Raw(RawDec::new_(TAG_FIELD_NAME)),
            DecodeStep::Value { kind: TokenKind::U64 } => ToyDecoder::U64(U64Dec::new_()),
            DecodeStep::Value {
                kind: TokenKind::String,
            } => ToyDecoder::Raw(RawDec::new_(TAG_STR)),
            DecodeStep::Value {
                kind: TokenKind::Bytes,
            } => ToyDecoder::Raw(RawDec::new_(TAG_BYTES)),
            DecodeStep::StructEnd => ToyDecoder::StructEnd(StructEndDec::new_()),
            DecodeStep::Done => unreachable!("Done 时不应创建 token"),
        }
    }

    fn finish_(self) -> Result<Sample, Self> {
        if self.step != DecodeStep::Done {
            return Err(self);
        }
        let ToyMessageDecoder {
            parser,
            named,
            step,
            active,
            total,
        } = self;
        match parser.finish_() {
            Ok(sample) => Ok(sample),
            Err(parser) => Err(ToyMessageDecoder {
                parser,
                named,
                step,
                active,
                total,
            }),
        }
    }
}

fn step_from_action_(action: DecodeAction, named: bool) -> DecodeStep {
    match action {
        DecodeAction::NeedStructBegin { .. } => DecodeStep::StructBegin,
        DecodeAction::NeedField { name, kind, .. } => {
            if named {
                DecodeStep::FieldName {
                    expected: name,
                    kind,
                }
            } else {
                DecodeStep::Value { kind }
            }
        }
        DecodeAction::NeedStructEnd => DecodeStep::StructEnd,
        DecodeAction::Done => DecodeStep::Done,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 字节/token 层：编码 token 机器
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeTokenStatus {
    Progress { written: usize, needed: usize },
    Done { written: usize },
}

enum ToyEncoder<'v> {
    StructBegin { fields: usize, pos: usize },
    FieldName { name: &'static str, pos: usize },
    U64 { value: u64, pos: usize },
    Raw {
        tag: u8,
        value: &'v [u8],
        pos: usize,
    },
    StructEnd { pos: usize },
}

impl ToyEncoder<'_> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, ProbeError> {
        let mut written = 0usize;
        loop {
            match self {
                ToyEncoder::StructBegin { fields, pos } => {
                    let bytes = [TAG_STRUCT_BEGIN, *fields as u8];
                    if *pos < bytes.len() {
                        if written == tx.len() {
                            return Ok(EncodeTokenStatus::Progress {
                                written,
                                needed: bytes.len() - *pos,
                            });
                        }
                        tx[written] = bytes[*pos];
                        written += 1;
                        *pos += 1;
                    }
                    if *pos == bytes.len() {
                        return Ok(EncodeTokenStatus::Done { written });
                    }
                }
                ToyEncoder::FieldName { name, pos } => {
                    let name = name.as_bytes();
                    let len = name.len();
                    match *pos {
                        0usize => {
                            if written == tx.len() {
                                return Ok(EncodeTokenStatus::Progress {
                                    written,
                                    needed: 2usize + len,
                                });
                            }
                            tx[written] = TAG_FIELD_NAME;
                            written += 1;
                            *pos = 1;
                        }
                        1usize => {
                            if written == tx.len() {
                                return Ok(EncodeTokenStatus::Progress {
                                    written,
                                    needed: 1usize + len,
                                });
                            }
                            tx[written] = len as u8;
                            written += 1;
                            *pos = 2;
                        }
                        _ => {
                            let mut index = *pos - 2usize;
                            while written < tx.len() && index < len {
                                tx[written] = name[index];
                                written += 1;
                                index += 1;
                            }
                            *pos = 2usize + index;
                            if index == len {
                                return Ok(EncodeTokenStatus::Done { written });
                            }
                            return Ok(EncodeTokenStatus::Progress {
                                written,
                                needed: len - index,
                            });
                        }
                    }
                }
                ToyEncoder::U64 { value, pos } => {
                    let bytes = value.to_be_bytes();
                    if *pos == 0usize {
                        if written == tx.len() {
                            return Ok(EncodeTokenStatus::Progress {
                                written,
                                needed: 9usize,
                            });
                        }
                        tx[written] = TAG_U64;
                        written += 1;
                        *pos = 1;
                    }
                    let mut payload = *pos - 1usize;
                    while written < tx.len() && payload < 8usize {
                        tx[written] = bytes[payload];
                        written += 1;
                        payload += 1;
                    }
                    *pos = 1usize + payload;
                    if payload == 8usize {
                        return Ok(EncodeTokenStatus::Done { written });
                    }
                    return Ok(EncodeTokenStatus::Progress {
                        written,
                        needed: 8usize - payload,
                    });
                }
                ToyEncoder::Raw { tag, value, pos } => {
                    let len = value.len();
                    if len > u8::MAX as usize {
                        return Err(ProbeError::new_(ErrorKind::Message(MessageError::UnexpectedToken), 0, 0));
                    }
                    match *pos {
                        0usize => {
                            if written == tx.len() {
                                return Ok(EncodeTokenStatus::Progress {
                                    written,
                                    needed: 2usize + len,
                                });
                            }
                            tx[written] = *tag;
                            written += 1;
                            *pos = 1;
                        }
                        1usize => {
                            if written == tx.len() {
                                return Ok(EncodeTokenStatus::Progress {
                                    written,
                                    needed: 1usize + len,
                                });
                            }
                            tx[written] = len as u8;
                            written += 1;
                            *pos = 2;
                        }
                        _ => {
                            let mut index = *pos - 2usize;
                            while written < tx.len() && index < len {
                                tx[written] = value[index];
                                written += 1;
                                index += 1;
                            }
                            *pos = 2usize + index;
                            if index == len {
                                return Ok(EncodeTokenStatus::Done { written });
                            }
                            return Ok(EncodeTokenStatus::Progress {
                                written,
                                needed: len - index,
                            });
                        }
                    }
                }
                ToyEncoder::StructEnd { pos } => {
                    if written == tx.len() {
                        return Ok(EncodeTokenStatus::Progress {
                            written,
                            needed: 1,
                        });
                    }
                    tx[written] = TAG_STRUCT_END;
                    written += 1;
                    *pos = 1;
                    return Ok(EncodeTokenStatus::Done { written });
                }
            }
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 产品机：编码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct ToyMessageEncoder<'v> {
    parser: SampleEncodeParser<'v>,
    named: bool,
    active: Option<(ToyEncoder<'v>, EncodeAck)>,
    total: usize,
}

impl<'v> ToyMessageEncoder<'v> {
    fn new_(value: &'v Sample, named: bool) -> Self {
        ToyMessageEncoder {
            parser: SampleEncodeParser::new_(value),
            named,
            active: None,
            total: 0,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, ProbeError> {
        let mut written = 0usize;
        loop {
            if let Some((active, _)) = self.active.as_mut() {
                match active.feed_(&mut tx[written..]) {
                    Ok(EncodeTokenStatus::Progress {
                        written: w,
                        needed,
                    }) => {
                        written += w;
                        self.total += written;
                        return Ok(EncodeMachineStatus::Progress { written, needed });
                    }
                    Ok(EncodeTokenStatus::Done { written: w }) => {
                        written += w;
                        let (_, ack) = self.active.take().expect("active 存在");
                        self.parser.ack_(ack);
                    }
                    Err(err) => {
                        return Err(err.rebase_(written, self.total + written));
                    }
                }
            } else {
                let action = self.parser.next_();
                match action {
                    EncodeAction::Done => {
                        self.total += written;
                        return Ok(EncodeMachineStatus::Success {
                            written,
                            sum: self.total,
                        });
                    }
                    EncodeAction::WriteFieldName { name } if !self.named => {
                        self.parser.ack_(EncodeAck::FieldName);
                        let _ = name;
                    }
                    action => {
                        let (encoder, ack) = self.make_encoder_(action);
                        self.active = Some((encoder, ack));
                    }
                }
            }
        }
    }

    fn make_encoder_(&self, action: EncodeAction<'v>) -> (ToyEncoder<'v>, EncodeAck) {
        match action {
            EncodeAction::WriteStructBegin { fields } => (
                ToyEncoder::StructBegin { fields, pos: 0 },
                EncodeAck::StructBegin,
            ),
            EncodeAction::WriteFieldName { name } => (
                ToyEncoder::FieldName { name, pos: 0 },
                EncodeAck::FieldName,
            ),
            EncodeAction::WriteU64(value) => (
                ToyEncoder::U64 { value, pos: 0 },
                EncodeAck::Value,
            ),
            EncodeAction::WriteString(value) => (
                ToyEncoder::Raw {
                    tag: TAG_STR,
                    value: value.as_bytes(),
                    pos: 0,
                },
                EncodeAck::Value,
            ),
            EncodeAction::WriteBytes(value) => (
                ToyEncoder::Raw {
                    tag: TAG_BYTES,
                    value,
                    pos: 0,
                },
                EncodeAck::Value,
            ),
            EncodeAction::WriteStructEnd => (ToyEncoder::StructEnd { pos: 0 }, EncodeAck::StructEnd),
            EncodeAction::Done => unreachable!("Done 不创建 token"),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动：同一产品机，不同窗口来源
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn encode_with_windows_(sample: &Sample, named: bool, window: usize) -> Vec<u8> {
    let mut encoder = ToyMessageEncoder::new_(sample, named);
    let mut out = Vec::new();
    loop {
        let mut tx = vec![0u8; window];
        match encoder.feed_(&mut tx).expect("编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                assert!(written > 0usize, "窗口足够时编码必须前进");
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return out;
            }
        }
    }
}

fn decode_with_windows_(bytes: &[u8], named: bool, window: usize) -> Result<Sample, ProbeError> {
    let mut decoder = ToyMessageDecoder::new_(named);
    let mut pos = 0usize;
    loop {
        let end = (pos + window).min(bytes.len());
        match decoder.feed_(&bytes[pos..end]) {
            Ok(DecodeMachineStatus::Progress { read, .. }) => {
                if read == 0usize && end < bytes.len() {
                    panic!("窗口未耗尽时解码必须前进");
                }
                pos += read;
            }
            Ok(DecodeMachineStatus::Success { .. }) => {
                return match decoder.finish_() {
                    Ok(sample) => Ok(sample),
                    Err(_) => panic!("Success 后取结果失败"),
                };
            }
            Err(err) => return Err(err),
        }
    }
}

/// 模拟异步窗口来源：窗口大小不同，但调用的是同一个产品机 `feed_`。
fn decode_with_queue_(bytes: &[u8], named: bool, window: usize) -> Result<Sample, ProbeError> {
    let mut queue: VecDeque<Vec<u8>> = VecDeque::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let end = (pos + window).min(bytes.len());
        queue.push_back(bytes[pos..end].to_vec());
        pos = end;
    }
    let mut decoder = ToyMessageDecoder::new_(named);
    while let Some(window) = queue.pop_front() {
        match decoder.feed_(&window) {
            Ok(DecodeMachineStatus::Progress { read, .. }) => {
                if read > window.len() {
                    panic!("读取量越过窗口");
                }
            }
            Ok(DecodeMachineStatus::Success { .. }) => {
                return match decoder.finish_() {
                    Ok(sample) => Ok(sample),
                    Err(_) => panic!("Success 后取结果失败"),
                };
            }
            Err(err) => return Err(err),
        }
    }
    panic!("输入耗尽但未完成");
}

fn sample_() -> Sample {
    Sample {
        id: 42u64,
        name: "hello".to_string(),
        data: vec![1u8, 2u8, 3u8],
    }
}

fn expected_named_() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[TAG_STRUCT_BEGIN, 3u8]);
    out.extend_from_slice(&[TAG_FIELD_NAME, 2u8, b'i', b'd']);
    out.push(TAG_U64);
    out.extend_from_slice(&42u64.to_be_bytes());
    out.extend_from_slice(&[TAG_FIELD_NAME, 4u8, b'n', b'a', b'm', b'e']);
    out.extend_from_slice(&[TAG_STR, 5u8, b'h', b'e', b'l', b'l', b'o']);
    out.extend_from_slice(&[TAG_FIELD_NAME, 4u8, b'd', b'a', b't', b'a']);
    out.extend_from_slice(&[TAG_BYTES, 3u8, 1u8, 2u8, 3u8]);
    out.push(TAG_STRUCT_END);
    out
}

fn expected_positional_() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[TAG_STRUCT_BEGIN, 3u8]);
    out.push(TAG_U64);
    out.extend_from_slice(&42u64.to_be_bytes());
    out.extend_from_slice(&[TAG_STR, 5u8, b'h', b'e', b'l', b'l', b'o']);
    out.extend_from_slice(&[TAG_BYTES, 3u8, 1u8, 2u8, 3u8]);
    out.push(TAG_STRUCT_END);
    out
}

fn main() {
    let sample = sample_();

    // 1. 编码：命名 / 位置模式，1 字节窗口
    let named = encode_with_windows_(&sample, true, 1usize);
    assert_eq!(named, expected_named_(), "命名模式字节不符");
    let positional = encode_with_windows_(&sample, false, 1usize);
    assert_eq!(positional, expected_positional_(), "位置模式字节不符");

    // 2. 解码：命名 / 位置模式，1 字节窗口
    assert_eq!(
        decode_with_windows_(&named, true, 1usize).expect("命名解码失败"),
        sample
    );
    assert_eq!(
        decode_with_windows_(&positional, false, 1usize).expect("位置解码失败"),
        sample
    );

    // 3. 同一个产品机换更大的窗口：字节/结果必须一致
    assert_eq!(encode_with_windows_(&sample, true, 7usize), named);
    assert_eq!(
        decode_with_windows_(&named, true, 3usize).expect("3 字节窗口解码失败"),
        sample
    );

    // 4. 模拟异步窗口来源：窗口先入队，再逐个喂给同一个产品机
    assert_eq!(
        decode_with_queue_(&named, true, 2usize).expect("队列窗口解码失败"),
        sample
    );

    // 5. 错误路径：struct 字段数不匹配
    let mut bad_count = named.clone();
    bad_count[1] = 2u8;
    let err = decode_with_windows_(&bad_count, true, 1usize).expect_err("字段数错误必须失败");
    assert_eq!(err.kind, ErrorKind::Message(MessageError::FieldCount));
    println!("field count error: {:?}", err);

    // 6. 错误路径：u64 tag 错误（把 0x03 改成 0x06）
    let u64_tag = 2usize
        + named[2usize..]
            .iter()
            .position(|byte| *byte == TAG_U64)
            .expect("存在 u64 tag");
    let mut bad_tag = named.clone();
    bad_tag[u64_tag] = TAG_STRUCT_END;
    let err = decode_with_windows_(&bad_tag, true, 1usize).expect_err("tag 错误必须失败");
    assert!(matches!(err.kind, ErrorKind::BadTag(_)));
    assert_eq!(err.sum, u64_tag);
    println!("bad tag error: {:?}", err);

    // 7. 错误路径：命名字段名不匹配（id -> ix）
    let id_pos = named
        .windows(2)
        .position(|pair| pair == [b'i', b'd'])
        .expect("存在 id 名字");
    let mut bad_name = named.clone();
    bad_name[id_pos] = b'x';
    let err = decode_with_windows_(&bad_name, true, 1usize).expect_err("名字不匹配必须失败");
    assert_eq!(err.kind, ErrorKind::NameMismatch);
    println!("name mismatch error: {:?}", err);

    println!(
        "event sm probe ok: named={} bytes, positional={} bytes",
        named.len(),
        positional.len()
    );
}
