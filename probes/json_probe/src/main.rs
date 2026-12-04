//! JSON 双层产品机探针（阶段 B 第一条路线）。
//!
//! 目标：验证「复用现有 `U64Decoder` / `StrDecoder` / `BytesDecoder` 作为叶子
//! token codec」是否可行。产品机只做 JSON 对象框架（`{`、`,`、`:`、`}`）和
//! 语义事件派发；标量/字符串/字节数组仍由 `json_denco` 的现有 codec 解码。
//!
//! 运行：`cargo run --offline`（在 json_probe 目录）。

use core::fmt;

use abs_buff::{
    Demand, SliceBuffRead, TrBuffRead, TrBuffTryRead,
    buffer::TrSegmRef,
    error::TrTaggedError,
};
use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
use abs_denco::de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder};
use abs_str::String;
use json_denco::{
    JsonDecodeError, JsonDecodeKind,
    de::{BytesDecoder, StrDecoder, U64Decoder},
};
use std::{alloc::Global, vec::Vec};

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
    NeedField,
    NeedValue { kind: TokenKind },
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageError {
    UnexpectedToken,
    WrongType,
    UnknownField,
    DuplicateField,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// schema：全 Optional 的 MaybeSample（JSON 对象）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

const FIELD_COUNT: usize = 3usize;
const FIELD_NAMES: [&str; FIELD_COUNT] = ["id", "name", "data"];
const FIELD_KINDS: [TokenKind; FIELD_COUNT] =
    [TokenKind::U64, TokenKind::String, TokenKind::Bytes];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MaybeSample {
    id: Option<u64>,
    name: Option<String<Global>>,
    data: Option<Vec<u8>>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 错误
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
            "json probe 错误 {:?}（read={}, sum={}）",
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
// 复合层：MaybeSample 的解码 parser
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParserState {
    Start,
    Fields,
    Value { field: usize },
    Done,
}

struct MaybeDecodeParser {
    state: ParserState,
    seen: [bool; FIELD_COUNT],
    id: Option<Option<u64>>,
    name: Option<Option<String<Global>>>,
    data: Option<Option<Vec<u8>>>,
}

impl MaybeDecodeParser {
    fn new_() -> Self {
        MaybeDecodeParser {
            state: ParserState::Start,
            seen: [false; FIELD_COUNT],
            id: None,
            name: None,
            data: None,
        }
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
                    (0usize, Value::U64(value)) => self.id = Some(Some(value)),
                    (1usize, Value::String(value)) => self.name = Some(Some(value)),
                    (2usize, Value::Bytes(value)) => self.data = Some(Some(value)),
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
            id: self.id.unwrap_or(None),
            name: self.name.unwrap_or(None),
            data: self.data.unwrap_or(None),
        })
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// JSON 对象框架 + 叶子 codec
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

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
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

struct JsonMessageDecoder<'a> {
    parser: &'a mut MaybeDecodeParser,
    state: &'a mut JsonDecodeState,
}

impl JsonMessageDecoder<'_> {
    fn json_error_(&self, read: usize) -> ProbeError {
        ProbeError::new_(
            ErrorKind::Json(JsonDecodeKind::InvalidSyntax),
            read,
            self.state.total + read,
        )
    }

    fn progress_(&mut self, read: usize, needed: usize) -> DecodeMachineStatus {
        self.state.total += read;
        DecodeMachineStatus::Progress { read, needed }
    }

    fn advance_(&mut self, event: TokenEvent<'_>, read: usize) -> Result<DecodeAction, ProbeError> {
        self.parser.on_event_(event).map_err(|err| {
            ProbeError::new_(
                ErrorKind::Message(err),
                read,
                self.state.total + read,
            )
        })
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
                let action = self.advance_(
                    TokenEvent::FieldKey(FieldKey::Name(&name)),
                    read,
                )?;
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

impl TrDecodeMachine for JsonMessageDecoder<'_> {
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
                    Ok(DecodeMachineStatus::Success { read: leaf_read, .. }) => {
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
                            // 不消费引号：交给 StrDecoder。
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
        MaybeSampleDecoder {
            parser: MaybeDecodeParser::new_(),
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
    type Machine<'a> = JsonMessageDecoder<'a>;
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
        match parser.finish_() {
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
        Ok(()) => decoder
            .try_into_output()
            .map_err(|_| DriveError::Contract),
        Err(err) => Err(err),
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
    for _ in 0usize..8192usize {
        if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future 在 8192 次轮询内仍未就绪");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 场景
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn decode_sync_bytes_(bytes: &[u8], capacity: usize) -> Result<MaybeSample, ProbeError> {
    let mut reader = std::io::BufReader::with_capacity(capacity, bytes);
    match decode_sync_(MaybeSampleDecoder::new_(), &mut reader) {
        Ok(sample) => Ok(sample),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("同步解码出现设备/契约错误：{other:?}"),
    }
}

fn decode_async_bytes_(bytes: &[u8], window_limit: usize) -> Result<MaybeSample, ProbeError> {
    let mut reader = SliceBuffRead::new(bytes);
    match block_on_(decode_async_(
        MaybeSampleDecoder::new_(),
        &mut reader,
        NonCancellableToken::new(),
        window_limit,
    )) {
        Ok(sample) => Ok(sample),
        Err(DriveError::Machine(err)) => Err(err),
        Err(other) => panic!("异步解码出现设备/契约错误：{other:?}"),
    }
}

fn full_sample_() -> MaybeSample {
    MaybeSample {
        id: Some(42u64),
        name: Some(String::from("hi")),
        data: Some(vec![1u8, 2u8, 3u8]),
    }
}

fn main() {
    let full = br#"{"id":42,"name":"hi","data":[1,2,3]}"#;

    // 1. 1 字节同步 + 1 字节异步
    let sync_full = decode_sync_bytes_(full, 1usize).expect("同步全字段解码");
    let async_full = decode_async_bytes_(full, 1usize).expect("异步全字段解码");
    assert_eq!(sync_full, full_sample_());
    assert_eq!(async_full, full_sample_());
    println!("全字段：sync/async 1 字节一致，{sync_full:?}");

    // 2. 空对象：全 Optional 全部缺省。
    let empty = decode_sync_bytes_(br#"{}"#, 1usize).expect("同步空对象");
    assert_eq!(empty, MaybeSample::default());
    assert_eq!(
        decode_async_bytes_(br#"{}"#, 1usize).expect("异步空对象"),
        MaybeSample::default()
    );
    println!("空对象：全 None");

    // 3. 任意顺序 / 部分字段（JSON 对象天然 Any）。
    let partial = br#"{"data":[9],"id":7}"#;
    let expected = MaybeSample {
        id: Some(7u64),
        name: None,
        data: Some(vec![9u8]),
    };
    assert_eq!(decode_sync_bytes_(partial, 1usize).expect("部分字段"), expected);
    assert_eq!(
        decode_async_bytes_(partial, 1usize).expect("部分字段异步"),
        expected
    );

    // 4. 错误路径：未知字段 / 重复字段 / 缺冒号。
    let unknown = decode_sync_bytes_(br#"{"z":1}"#, 1usize).expect_err("未知字段");
    let unknown2 = decode_sync_bytes_(br#"{"zzz":1}"#, 1usize).expect_err("未知字段2");
    assert_eq!(
        unknown.kind,
        ErrorKind::Message(MessageError::UnknownField)
    );
    let duplicate =
        decode_sync_bytes_(br#"{"id":1,"id":2}"#, 1usize).expect_err("重复字段");
    assert_eq!(
        duplicate.kind,
        ErrorKind::Message(MessageError::DuplicateField)
    );
    let colon = decode_sync_bytes_(br#"{"id" 1}"#, 1usize).expect_err("缺冒号");
    assert_eq!(colon.kind, ErrorKind::Json(JsonDecodeKind::InvalidSyntax));
    println!("错误路径：{unknown:?} / {unknown2:?} / {duplicate:?} / {colon:?}");

    // 5. 叶子 codec 的错误偏移（数字溢出由 U64Decoder 报）。
    let overflow = decode_sync_bytes_(
        br#"{"id":999999999999999999999999999999}"#,
        1usize,
    )
    .expect_err("数字溢出");
    assert_eq!(
        overflow.kind,
        ErrorKind::Json(JsonDecodeKind::NumberOverflow)
    );
    println!("U64 溢出：{overflow:?}");

    println!("json probe ok");
}
