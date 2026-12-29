//! JSON P1 标量叶子（`u8`..`u128` / `i8`..`i128` / `f32` / `f64` / `bool` /
//! `char` / `()`）的 1 字节窗口 wire 集成测试。
//!
//! 手写最小单叶子 parser（`start` → `NeedValue{kind}`；收到 `Value` 后 `Done`）
//! 与 generator（`next` → `WriteValue`），覆盖：
//!
//! * 逐类型 1 字节输出窗口同步编码 + 1 字节输入窗口同步解码的往返；
//! * 精确 wire 文本断言（十进制整数、最短往返浮点、`true`/`false`、JSON 字符串
//!   转义、`null`）；
//! * 数字语法 / 范围 / 浮点溢出 / char 标量数 / bool 字面量 / NaN·Inf 编码 /
//!   截断等错误用例；
//! * leaf `Option<T>`（`OptionRepr::Null`）与 `Vec<Option<T>>`
//!   （`allow_null`）对新型标量的分派；
//! * 真实异步 `abs_buff` 驱动（1 字节 demand）与同步结果一致。
//!
//! 数字 token 需要看到一个非数字字节才能判定结束（流式解码没有 EOF 信号），
//! 因此同步/异步解码 helper 在 wire 末尾统一补一个 JSON 空白作为边界；字符串、
//! 布尔与 `null` 自带边界，补空白不影响结果。
//!
//! 测试文件允许 `std` 与异步写侧的 `MaybeUninit` unsafe（沿用基线 driver，
//! 注释说明来源）。

use core::{fmt, mem::MaybeUninit, ops::DerefMut, ptr::slice_from_raw_parts_mut};
use std::{
    io::{BufRead, BufReader},
    vec::Vec,
};

use abs_buff::{
    Demand, SliceBuffRead, SliceBuffWrite, TrBuffRead, TrBuffTryRead, TrBuffTryWrite, TrBuffWrite,
    buffer::{TrSegmMut, TrSegmRef},
    error::TrTaggedError,
};
use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine},
    message::{
        DecodeAction, ElemKind, EncodeAck, EncodeAction, EncodeValue, OptionRepr, TagWidth,
        TokenEvent, TokenKind, TrMessageDecoder, TrMessageEncoder, TrMessageError, ValueRef,
    },
};
use json_denco::{
    JsonDecodeKind, JsonEncodeError, JsonEncodeKind,
    message::{
        JsonDecodeState, JsonEncodeState, JsonFormatConfig, JsonMessageDecodeError,
        JsonMessageDecodeKind, JsonMessageDecoder, JsonMessageEncoder,
    },
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 标量样本值
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 单叶子样本值（owned；与 `abs_denco::message` 的标量种类一一对应）。
#[derive(Clone, Debug, PartialEq)]
enum Scalar {
    /// `u8`。
    U8(u8),
    /// `u16`。
    U16(u16),
    /// `u32`。
    U32(u32),
    /// `u64`。
    U64(u64),
    /// `u128`。
    U128(u128),
    /// `i8`。
    I8(i8),
    /// `i16`。
    I16(i16),
    /// `i32`。
    I32(i32),
    /// `i64`。
    I64(i64),
    /// `i128`。
    I128(i128),
    /// `f32`。
    F32(f32),
    /// `f64`。
    F64(f64),
    /// `bool`。
    Bool(bool),
    /// `char`。
    Char(char),
    /// `()`。
    Unit,
}

impl Scalar {
    /// 该样本对应的语义种类。
    fn kind_(&self) -> TokenKind {
        match *self {
            Scalar::U8(_) => TokenKind::U8,
            Scalar::U16(_) => TokenKind::U16,
            Scalar::U32(_) => TokenKind::U32,
            Scalar::U64(_) => TokenKind::U64,
            Scalar::U128(_) => TokenKind::U128,
            Scalar::I8(_) => TokenKind::I8,
            Scalar::I16(_) => TokenKind::I16,
            Scalar::I32(_) => TokenKind::I32,
            Scalar::I64(_) => TokenKind::I64,
            Scalar::I128(_) => TokenKind::I128,
            Scalar::F32(_) => TokenKind::F32,
            Scalar::F64(_) => TokenKind::F64,
            Scalar::Bool(_) => TokenKind::Bool,
            Scalar::Char(_) => TokenKind::Char,
            Scalar::Unit => TokenKind::Unit,
        }
    }

    /// 该样本对应的编码侧载荷。
    fn value_ref_(&self) -> ValueRef<'static> {
        match *self {
            Scalar::U8(value) => ValueRef::U8(value),
            Scalar::U16(value) => ValueRef::U16(value),
            Scalar::U32(value) => ValueRef::U32(value),
            Scalar::U64(value) => ValueRef::U64(value),
            Scalar::U128(value) => ValueRef::U128(value),
            Scalar::I8(value) => ValueRef::I8(value),
            Scalar::I16(value) => ValueRef::I16(value),
            Scalar::I32(value) => ValueRef::I32(value),
            Scalar::I64(value) => ValueRef::I64(value),
            Scalar::I128(value) => ValueRef::I128(value),
            Scalar::F32(value) => ValueRef::F32(value),
            Scalar::F64(value) => ValueRef::F64(value),
            Scalar::Bool(value) => ValueRef::Bool(value),
            Scalar::Char(value) => ValueRef::Char(value),
            Scalar::Unit => ValueRef::Null,
        }
    }
}

/// 从解码事件还原 owned 标量；`(kind, value)` 不匹配时返回 `None`。
fn scalar_from_event_(kind: TokenKind, value: ValueRef<'_>) -> Option<Scalar> {
    match (kind, value) {
        (TokenKind::U8, ValueRef::U8(value)) => Some(Scalar::U8(value)),
        (TokenKind::U16, ValueRef::U16(value)) => Some(Scalar::U16(value)),
        (TokenKind::U32, ValueRef::U32(value)) => Some(Scalar::U32(value)),
        (TokenKind::U64, ValueRef::U64(value)) => Some(Scalar::U64(value)),
        (TokenKind::U128, ValueRef::U128(value)) => Some(Scalar::U128(value)),
        (TokenKind::I8, ValueRef::I8(value)) => Some(Scalar::I8(value)),
        (TokenKind::I16, ValueRef::I16(value)) => Some(Scalar::I16(value)),
        (TokenKind::I32, ValueRef::I32(value)) => Some(Scalar::I32(value)),
        (TokenKind::I64, ValueRef::I64(value)) => Some(Scalar::I64(value)),
        (TokenKind::I128, ValueRef::I128(value)) => Some(Scalar::I128(value)),
        (TokenKind::F32, ValueRef::F32(value)) => Some(Scalar::F32(value)),
        (TokenKind::F64, ValueRef::F64(value)) => Some(Scalar::F64(value)),
        (TokenKind::Bool, ValueRef::Bool(value)) => Some(Scalar::Bool(value)),
        (TokenKind::Char, ValueRef::Char(value)) => Some(Scalar::Char(value)),
        (TokenKind::Unit, ValueRef::Null) => Some(Scalar::Unit),
        _ => None,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 最小单叶子 parser / generator
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// JSON 忽略 tag/width，用固定占位值。
const JSON_TAG_WIDTH: TagWidth = TagWidth::U16;

/// 单叶子 parser：`start` 要求一个已知 kind 的叶子，收到后返回 `Done`。
#[derive(Debug)]
struct ScalarParser {
    kind_: TokenKind,
    value_: Option<Scalar>,
}

impl ScalarParser {
    fn new_(kind: TokenKind) -> Self {
        ScalarParser {
            kind_: kind,
            value_: None,
        }
    }
}

impl TrMessageDecoder for ScalarParser {
    type Output = Scalar;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue { kind: self.kind_ }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value { kind, value } => {
                if kind != self.kind_ {
                    return Err(TrMessageError::WrongType);
                }
                let scalar = scalar_from_event_(kind, value).ok_or(TrMessageError::WrongType)?;
                self.value_ = Some(scalar);
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Scalar, Self> {
        match self.value_ {
            Some(value_) => Ok(value_),
            None => Err(self),
        }
    }
}

/// 单叶子 generator：`next` 给出 `WriteValue`，收到 `Value` ack 后 `Done`。
struct ScalarGen<'v> {
    value_: &'v Scalar,
    acked_: bool,
}

impl<'v> ScalarGen<'v> {
    fn new_(value: &'v Scalar) -> Self {
        ScalarGen {
            value_: value,
            acked_: false,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for ScalarGen<'v> {
    type Value = Scalar;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.acked_ {
            EncodeAction::Done
        } else {
            EncodeAction::WriteValue {
                kind: self.value_.kind_(),
                value: EncodeValue::from(self.value_.value_ref_()),
            }
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if matches!(ack, EncodeAck::Value) {
            self.acked_ = true;
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// leaf Option / Vec<Option<T>> parser（验证 null 分派对新型标量生效）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// leaf `Option<T>` 的解析状态。
#[derive(Clone, Debug, PartialEq)]
enum OptionalState {
    /// 还没收到值。
    Pending,
    /// 收到显式 `null`（`OptionRepr::Null`）。
    Null,
    /// 收到正常值。
    Value(Scalar),
}

/// leaf `Option<T>` parser：`NeedValue` 下 `Value{kind, Null}` 记为 `None`。
#[derive(Debug)]
struct OptionalParser {
    kind_: TokenKind,
    state_: OptionalState,
}

impl OptionalParser {
    fn new_(kind: TokenKind) -> Self {
        OptionalParser {
            kind_: kind,
            state_: OptionalState::Pending,
        }
    }
}

impl TrMessageDecoder for OptionalParser {
    type Output = Option<Scalar>;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue { kind: self.kind_ }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value { kind, value } if kind == self.kind_ => {
                self.state_ = match value {
                    ValueRef::Null => OptionalState::Null,
                    other => {
                        let scalar =
                            scalar_from_event_(kind, other).ok_or(TrMessageError::WrongType)?;
                        OptionalState::Value(scalar)
                    }
                };
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Option<Scalar>, Self> {
        match self.state_ {
            OptionalState::Pending => Err(self),
            OptionalState::Null => Ok(None),
            OptionalState::Value(value_) => Ok(Some(value_)),
        }
    }
}

/// `Vec<Option<leaf>>` parser：元素位置用 `allow_null=true`。
#[derive(Debug)]
struct OptionalElemsParser {
    kind_: TokenKind,
    values_: Vec<Option<Scalar>>,
    done_: bool,
}

impl OptionalElemsParser {
    fn new_(kind: TokenKind) -> Self {
        OptionalElemsParser {
            kind_: kind,
            values_: Vec::new(),
            done_: false,
        }
    }
}

impl TrMessageDecoder for OptionalElemsParser {
    type Output = Vec<Option<Scalar>>;

    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::SeqBegin { .. } => Ok(DecodeAction::NeedElemOrEnd {
                elem: ElemKind::Value(self.kind_),
                allow_null: true,
            }),
            TokenEvent::Value { kind, value } if kind == self.kind_ => {
                match value {
                    ValueRef::Null => self.values_.push(None),
                    other => {
                        let scalar =
                            scalar_from_event_(kind, other).ok_or(TrMessageError::WrongType)?;
                        self.values_.push(Some(scalar));
                    }
                }
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(self.kind_),
                    allow_null: true,
                })
            }
            TokenEvent::SeqEnd => {
                self.done_ = true;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Vec<Option<Scalar>>, Self> {
        if self.done_ {
            Ok(self.values_)
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 同步 / 异步驱动（自包含；异步写侧沿用基线 MaybeUninit 契约）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 解码驱动错误（测试本地）。
#[derive(Debug)]
enum DecodeFailure {
    /// 状态机错误。
    Machine(JsonMessageDecodeError),
    /// 设备错误：测试只把它转成 `expect` 的 Debug 输出，字段本身不再单独读取。
    Io(#[allow(dead_code)] std::io::Error),
    /// 窗口/协议契约失败。
    Contract,
}

/// 紧凑 JSON 的默认配置。
fn compact_config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

/// `OptionRepr::Null` 配置（leaf `Option<T>` 用显式 `null`）。
fn option_null_config_() -> JsonFormatConfig {
    let mut config = JsonFormatConfig::compact_default();
    config.message.option_repr = OptionRepr::Null;
    config
}

/// 在 wire 末尾补一个 JSON 空白，作为顶层裸数字 token 的结束边界。
///
/// 流式解码没有 EOF 信号，数字 token 必须看到一个非数字字节才能结束；字符串、
/// 布尔与 `null` 自带边界，补空白不会影响它们的结果（解码成功即停止）。
fn bounded_(wire: &[u8]) -> Vec<u8> {
    let mut bytes = wire.to_vec();
    bytes.push(b' ');
    bytes
}

/// 1 字节输出窗口的同步编码（通用 generator）。
fn encode_sync_generic_<'v, G: TrMessageEncoder<'v>>(
    generator: &mut G,
    config: &JsonFormatConfig,
) -> Result<Vec<u8>, JsonEncodeError> {
    let mut state = JsonEncodeState::new();
    let mut machine = JsonMessageEncoder::new(generator, &mut state, config);
    let mut out = Vec::new();
    let mut window = [0u8; 1usize];
    loop {
        match machine.feed(&mut window) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                out.extend_from_slice(&window[..written]);
            }
            Ok(EncodeMachineStatus::Success { written, .. }) => {
                out.extend_from_slice(&window[..written]);
                return Ok(out);
            }
            Err(error) => return Err(error),
        }
    }
}

/// 单叶子同步编码（1 字节窗口）。
fn encode_scalar_(value: &Scalar) -> Result<Vec<u8>, JsonEncodeError> {
    let config = compact_config_();
    let mut generator = ScalarGen::new_(value);
    encode_sync_generic_(&mut generator, &config)
}

/// 1 字节输入窗口的同步解码（通用 parser）。
///
/// EOF 视为 token 层截断：按驱动语义合成
/// `JsonMessageDecodeKind::Token(UnexpectedEof)`，偏移为已消费字节数。
fn decode_sync_generic_<P: TrMessageDecoder>(
    mut parser: P,
    bytes: &[u8],
    config: &JsonFormatConfig,
) -> Result<P::Output, DecodeFailure> {
    let mut state = JsonDecodeState::new();
    let mut reader = BufReader::with_capacity(1usize, bytes);
    let mut consumed = 0usize;
    let outcome: Result<(), DecodeFailure> = {
        let mut machine = JsonMessageDecoder::new(&mut parser, &mut state, config);
        loop {
            let window = reader.fill_buf().map_err(DecodeFailure::Io)?;
            if window.is_empty() {
                break Err(DecodeFailure::Machine(JsonMessageDecodeError::new(
                    JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof),
                    0usize,
                    consumed,
                )));
            }
            match machine.feed(window) {
                Ok(DecodeMachineStatus::Progress { read, .. }) => {
                    if read > window.len() {
                        break Err(DecodeFailure::Contract);
                    }
                    reader.consume(read);
                    consumed += read;
                    if read == 0usize {
                        break Err(DecodeFailure::Contract);
                    }
                }
                Ok(DecodeMachineStatus::Success { read, .. }) => {
                    if read > window.len() {
                        break Err(DecodeFailure::Contract);
                    }
                    reader.consume(read);
                    break Ok(());
                }
                Err(error) => {
                    let read = error.read();
                    if read > window.len() {
                        break Err(DecodeFailure::Contract);
                    }
                    reader.consume(read);
                    break Err(DecodeFailure::Machine(error));
                }
            }
        }
    };
    outcome?;
    parser.finish().map_err(|_| DecodeFailure::Contract)
}

/// 单叶子同步解码（1 字节窗口，wire 末尾自动补空白边界）。
fn decode_scalar_(kind: TokenKind, wire: &[u8]) -> Result<Scalar, DecodeFailure> {
    let config = compact_config_();
    decode_sync_generic_(ScalarParser::new_(kind), &bounded_(wire), &config)
}

/// 单叶子同步解码（1 字节窗口，不补边界；截断用例专用）。
fn decode_scalar_raw_(kind: TokenKind, bytes: &[u8]) -> Result<Scalar, DecodeFailure> {
    let config = compact_config_();
    decode_sync_generic_(ScalarParser::new_(kind), bytes, &config)
}

/// 通用异步编码核心（1 字节 demand）。
async fn encode_async_generic_<'v, G, W, C>(
    generator: &mut G,
    config: &JsonFormatConfig,
    writer: &mut W,
    cancel: C,
) -> Result<usize, String>
where
    G: TrMessageEncoder<'v>,
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
    <W as TrBuffTryWrite<u8>>::Err: fmt::Display,
{
    let mut state = JsonEncodeState::new();
    let mut machine = JsonMessageEncoder::new(generator, &mut state, config);
    let mut st = machine
        .status()
        .map_err(|error| format!("编码状态机错误：{error}"))?;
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
                    // 沿用基线 driver 的异步编码写入方式：输出缓冲是
                    // `MaybeUninit<u8>`，状态机按「写入后立即提交有效前缀」的契约
                    // 填充，因此这里把未初始化区视作可写字节切片。该 unsafe 块
                    // 来自基线 driver，不是本次新增。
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
                        Err(error) => {
                            let written = error.written();
                            if written > buff.len() {
                                let _ = unsafe { buff.commit_unchecked(0usize) };
                                return Err(String::from("异步编码窗口契约失败"));
                            }
                            let _ = unsafe { buff.commit_unchecked(written) };
                            return Err(format!("异步编码失败：{error}"));
                        }
                    }
                }
            }
            if let Some(error) = x.pick_right()
                && error.err_tag().should_terminate()
            {
                return Err(format!("异步编码设备错误：{error:?}"));
            }
        }
        if let Some(consumed) = st.total_consumed() {
            return Ok(consumed);
        }
    }
}

/// 通用异步编码（输出到 512 字节缓冲）。
fn encode_async_generic_bytes_<'v, G: TrMessageEncoder<'v>>(
    generator: &mut G,
    config: &JsonFormatConfig,
) -> Result<Vec<u8>, String> {
    let mut buf = [0u8; 512usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(encode_async_generic_(
        generator,
        config,
        &mut writer,
        NonCancellableToken::new(),
    ))?;
    Ok(buf[..sum].to_vec())
}

/// 单叶子真实异步编码（1 字节 demand）。
fn encode_scalar_async_(value: &Scalar) -> Result<Vec<u8>, String> {
    let config = compact_config_();
    let mut generator = ScalarGen::new_(value);
    encode_async_generic_bytes_(&mut generator, &config)
}

/// 异步解码错误（结构化，便于断言类别与偏移）。
#[derive(Debug)]
enum AsyncDecodeFailure {
    /// 状态机错误。
    Machine(#[allow(dead_code)] JsonMessageDecodeError),
    /// 设备/契约错误：测试只把它转成 Debug 输出，字段本身不再单独读取。
    Other(#[allow(dead_code)] String),
}

/// 通用异步解码核心（1 字节 demand）。
async fn decode_async_generic_<P: TrMessageDecoder, R, C>(
    parser: &mut P,
    config: &JsonFormatConfig,
    reader: &mut R,
    cancel: C,
) -> Result<(), AsyncDecodeFailure>
where
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
    <R as TrBuffTryRead<u8>>::Err: fmt::Display,
{
    let mut state = JsonDecodeState::new();
    let mut machine = JsonMessageDecoder::new(parser, &mut state, config);
    let mut st = machine.status().map_err(AsyncDecodeFailure::Machine)?;
    'drive: loop {
        if matches!(st, DecodeMachineStatus::Success { .. }) {
            return Ok(());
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
                            break 'drive Err(AsyncDecodeFailure::Other(String::from(
                                "异步解码窗口契约失败",
                            )));
                        }
                        let _ = manual.commit(read);
                        fed += piece_len;
                        consumed += read;
                        if !matches!(st, DecodeMachineStatus::Progress { .. }) {
                            break;
                        }
                    }
                    Err(error) => {
                        let read = error.read();
                        if read > piece_len {
                            let _ = manual.commit(0usize);
                            break 'drive Err(AsyncDecodeFailure::Other(String::from(
                                "异步解码窗口契约失败",
                            )));
                        }
                        let _ = manual.commit(read);
                        break 'drive Err(AsyncDecodeFailure::Machine(error));
                    }
                }
            }
            if fed > 0usize
                && consumed == 0usize
                && matches!(st, DecodeMachineStatus::Progress { .. })
            {
                break 'drive Err(AsyncDecodeFailure::Other(String::from(
                    "异步解码窗口契约失败",
                )));
            }
        }
        if let Some(error) = x.pick_right()
            && error.err_tag().should_terminate()
            && matches!(st, DecodeMachineStatus::Progress { .. })
        {
            break 'drive Err(AsyncDecodeFailure::Other(format!(
                "异步解码设备错误：{error:?}"
            )));
        }
    }
}

/// 通用异步解码（返回 parser 的 `Output`）。
fn decode_async_generic_output_<P: TrMessageDecoder>(
    mut parser: P,
    bytes: &[u8],
    config: &JsonFormatConfig,
) -> Result<P::Output, AsyncDecodeFailure> {
    let mut reader = SliceBuffRead::new(bytes);
    block_on_(decode_async_generic_(
        &mut parser,
        config,
        &mut reader,
        NonCancellableToken::new(),
    ))?;
    parser
        .finish()
        .map_err(|_| AsyncDecodeFailure::Other(String::from("协议未完成")))
}

/// 单叶子真实异步解码（1 字节 demand，wire 末尾自动补空白边界）。
fn decode_scalar_async_(kind: TokenKind, wire: &[u8]) -> Result<Scalar, String> {
    let config = compact_config_();
    decode_async_generic_output_(ScalarParser::new_(kind), &bounded_(wire), &config)
        .map_err(|error| format!("{error:?}"))
}

fn block_on_<F>(fut: F) -> F::Output
where
    F: core::future::Future,
{
    let mut fut = core::pin::pin!(fut);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    for _ in 0usize..16384usize {
        if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future 在 16384 次轮询内仍未就绪");
}

/// 断言解码结果是 token 层指定 kind 的错误。
fn assert_decode_kind_(kind: TokenKind, wire: &[u8], expected: JsonDecodeKind) {
    match decode_scalar_(kind, wire) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(error.kind(), JsonMessageDecodeKind::Token(expected));
        }
        other => panic!("期望 token 错误 {expected:?}，实际 {other:?}"),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 精确 wire 文本
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证各标量的精确 JSON wire 文本。
/// Verify the exact JSON wire text of every scalar kind.
///
/// - 目标 / Goal：整数十进制（含 `u128::MAX`、`i128::MIN`）、浮点最短往返
///   （`f32` 1.5、`f64` 0.1）、`true`/`false`、`char` 的 JSON 字符串转义
///   （`é` 直写 UTF-8，`"`/`\`/`\n` 短转义，`\u{1}` 写 `\u0001`）、`()` 写 `null`。
///   / Integers use decimal (including `u128::MAX` and `i128::MIN`), floats use
///   shortest round-trip (`1.5` / `0.1`), bools use `true`/`false`, `char` uses
///   JSON string escaping (`é` as UTF-8, short escapes for `"`/`\`/`\n`, and
///   `\u0001` for U+0001), and `()` uses `null`.
/// - 手段 / Method：对每个样本做 1 字节输出窗口同步编码，与手写字节逐字节比较。
///   / Encode every sample through a 1-byte output window and compare with the
///   hand-written bytes.
/// - 判定 / Criteria：编码结果与手写字节序列完全相等。
///   / The encoded bytes equal the hand-written byte sequences.
#[test]
fn wire_exact_bytes_() {
    let cases: Vec<(Scalar, Vec<u8>)> = vec![
        (Scalar::U8(200u8), b"200".to_vec()),
        (Scalar::I8(-1i8), b"-1".to_vec()),
        (
            Scalar::U128(u128::MAX),
            b"340282366920938463463374607431768211455".to_vec(),
        ),
        (
            Scalar::I128(i128::MIN),
            b"-170141183460469231731687303715884105728".to_vec(),
        ),
        (Scalar::F32(1.5f32), b"1.5".to_vec()),
        (Scalar::F64(0.1f64), b"0.1".to_vec()),
        (Scalar::Bool(true), b"true".to_vec()),
        (Scalar::Bool(false), b"false".to_vec()),
        (Scalar::Char('é'), "\"é\"".as_bytes().to_vec()),
        (Scalar::Char('"'), b"\"\\\"\"".to_vec()),
        (Scalar::Char('\\'), b"\"\\\\\"".to_vec()),
        (Scalar::Char('\n'), b"\"\\n\"".to_vec()),
        (Scalar::Char('\u{1}'), b"\"\\u0001\"".to_vec()),
        (Scalar::Unit, b"null".to_vec()),
    ];
    for (value, expected) in cases {
        let wire = encode_scalar_(&value)
            .unwrap_or_else(|error| panic!("{:?} 编码不应失败：{error}", value));
        assert_eq!(wire, expected, "{value:?} 的 wire 文本不符");
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 往返
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 构造覆盖逐类型与边界值的标量样本。
///
/// 说明：`char` 的控制字符（如 `\u{1}`）编码成 `\u00XX`，解码侧支持
/// `\uXXXX`（含代理对），因此控制字符也可以进入往返样本。
fn scalar_samples_() -> Vec<Scalar> {
    vec![
        Scalar::U8(0u8),
        Scalar::U8(u8::MAX),
        Scalar::U16(u16::MAX),
        Scalar::U32(u32::MAX),
        Scalar::U64(u64::MAX),
        Scalar::U128(0u128),
        Scalar::U128(u128::MAX),
        Scalar::I8(i8::MIN),
        Scalar::I8(i8::MAX),
        Scalar::I16(i16::MIN),
        Scalar::I32(i32::MAX),
        Scalar::I64(i64::MIN),
        Scalar::I128(0i128),
        Scalar::I128(i128::MIN),
        Scalar::I128(i128::MAX),
        Scalar::F32(0.0f32),
        Scalar::F32(-0.25f32),
        Scalar::F32(1.5f32),
        Scalar::F32(f32::MAX),
        Scalar::F32(f32::MIN_POSITIVE),
        Scalar::F64(0.0f64),
        Scalar::F64(-0.5f64),
        Scalar::F64(0.1f64),
        Scalar::F64(f64::MAX),
        Scalar::Bool(true),
        Scalar::Bool(false),
        Scalar::Char('a'),
        Scalar::Char('é'),
        Scalar::Char('中'),
        Scalar::Char('😀'),
        Scalar::Char('"'),
        Scalar::Char('\\'),
        Scalar::Char('\n'),
        Scalar::Char('\t'),
        Scalar::Char('\r'),
        Scalar::Char('\u{8}'),
        Scalar::Char('\u{c}'),
        Scalar::Char('\u{1}'),
        Scalar::Unit,
    ]
}

/// 验证逐类型标量的 1 字节窗口 sync 编码 → sync 解码往返。
/// Verify one-byte-window sync encode then decode round-trip for every scalar.
///
/// - 目标 / Goal：每种标量（含 `u128::MAX`、`i128::MIN`、`f32`/`f64` 极值与
///   控制字符 `char`）在 1 字节输出窗口下编码、1 字节输入窗口下解回原值。
///   / Every scalar (including extremes and control-char `char`) round-trips
///   through 1-byte output and 1-byte input windows.
/// - 手段 / Method：对样本集逐个编码，再在末尾补 token 边界后同步解码。
///   / Encode each sample, append a token boundary, then decode synchronously.
/// - 判定 / Criteria：解码值与原样本 `PartialEq` 相等。
///   / The decoded value equals the sample under `PartialEq`.
#[test]
fn sync_roundtrip_all_scalars_() {
    for value in scalar_samples_() {
        let wire = encode_scalar_(&value)
            .unwrap_or_else(|error| panic!("{:?} 编码不应失败：{error}", value));
        let decoded = decode_scalar_(value.kind_(), &wire)
            .unwrap_or_else(|error| panic!("{:?} 解码不应失败：{error:?}", value));
        assert_eq!(decoded, value, "{value:?} 往返不一致");
    }
}

/// 验证大整数文本与窄类型范围的组合（不经过浮点中转）。
/// Verify big-integer text combined with narrow target ranges.
///
/// - 目标 / Goal：同一条十进制文本对不同宽度的目标分别做精确范围检查；`u128`
///   全串与 `i128::MIN` 往返保持精确（十进制路径不经过 `f64`）；`i128` 的
///   幅度 `2^127` 只允许带负号（正值报 `OutOfRange`）。
///   / The same decimal text is range-checked per target width, `u128` /
///   `i128::MIN` stay exact through the decimal path, and the `2^127` magnitude
///   is only accepted with a minus sign for `i128`.
/// - 手段 / Method：以 `{u128::MAX}` 文本解 `u128` 目标成功、解 `u64` 目标报
///   `OutOfRange`；以 `i128::MIN` 文本解 `i128` 目标成功、解 `i64` 目标报
///   `OutOfRange`；以正值 `2^127` 文本解 `i128` 目标报 `OutOfRange`。
///   / Decode `{u128::MAX}` into `u128` (ok) and `u64` (OutOfRange), `i128::MIN`
///   into `i128` (ok) and `i64` (OutOfRange), and positive `2^127` into `i128`
///   (OutOfRange).
/// - 判定 / Criteria：宽目标值精确；窄目标与正 `2^127` 的错误类别为
///   `Token(OutOfRange)`。
///   / Wide targets are exact; narrow targets and positive `2^127` report
///   `Token(OutOfRange)`.
#[test]
fn wide_text_narrow_target_range_() {
    let wire = encode_scalar_(&Scalar::U128(u128::MAX)).expect("u128::MAX 编码不应失败");
    assert_eq!(
        decode_scalar_(TokenKind::U128, &wire).expect("u128 目标解码不应失败"),
        Scalar::U128(u128::MAX)
    );
    assert_decode_kind_(TokenKind::U64, &wire, JsonDecodeKind::OutOfRange);

    let wire = encode_scalar_(&Scalar::I128(i128::MIN)).expect("i128::MIN 编码不应失败");
    assert_eq!(
        decode_scalar_(TokenKind::I128, &wire).expect("i128 目标解码不应失败"),
        Scalar::I128(i128::MIN)
    );
    assert_decode_kind_(TokenKind::I64, &wire, JsonDecodeKind::OutOfRange);

    // 正值 2^127：幅度与 i128::MIN 相同，但没有负号，超出 i128::MAX。
    assert_decode_kind_(
        TokenKind::I128,
        b"170141183460469231731687303715884105728",
        JsonDecodeKind::OutOfRange,
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码错误：语法 / 范围 / 浮点 / char / bool / 截断
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证无符号目标的负值/超范围报 `OutOfRange`，`-0` 按 0 接受。
/// Verify negative and out-of-range values report `OutOfRange`, while `-0` is 0.
///
/// - 目标 / Goal：`u8` 收到 `-300`、`-1`、`256` 报 `OutOfRange`（负非零与幅度
///   超范围）；`-0` 按 0 接受（无符号目标的既定默认）。
///   / `u8` reports `OutOfRange` for `-300`/`-1`/`256`; `-0` is accepted as 0.
/// - 手段 / Method：同一 `u8` parser 解码这四段 wire。
///   / Decode the four wires with the same `u8` parser.
/// - 判定 / Criteria：前三者错误类别为 `Token(OutOfRange)`，`-0` 解出 `U8(0)`。
///   / The first three report `Token(OutOfRange)`; `-0` yields `U8(0)`.
#[test]
fn error_unsigned_negative_and_range_() {
    assert_decode_kind_(TokenKind::U8, b"-300", JsonDecodeKind::OutOfRange);
    assert_decode_kind_(TokenKind::U8, b"-1", JsonDecodeKind::OutOfRange);
    assert_decode_kind_(TokenKind::U8, b"256", JsonDecodeKind::OutOfRange);
    assert_eq!(
        decode_scalar_(TokenKind::U8, b"-0").expect("-0 对无符号目标应按 0 接受"),
        Scalar::U8(0u8)
    );
}

/// 验证整数目标的严格 JSON 数字语法。
/// Verify strict JSON number syntax for integer targets.
///
/// - 目标 / Goal：前导零 `01`、小数 `1.5`、指数 `1e3` 都不是合法 JSON 整数，
///   分别报 `InvalidSyntax`；`+1` 同样非法。
///   / Leading zero `01`, fraction `1.5`, exponent `1e3` and `+1` are not valid
///   JSON integers and report `InvalidSyntax`.
/// - 手段 / Method：用 `u8` parser 解码这四段 wire。
///   / Decode the four wires with the `u8` parser.
/// - 判定 / Criteria：四者错误类别都是 `Token(InvalidSyntax)`。
///   / All four report `Token(InvalidSyntax)`.
#[test]
fn error_integer_syntax_() {
    assert_decode_kind_(TokenKind::U8, b"01", JsonDecodeKind::InvalidSyntax);
    assert_decode_kind_(TokenKind::U8, b"1.5", JsonDecodeKind::InvalidSyntax);
    assert_decode_kind_(TokenKind::U8, b"1e3", JsonDecodeKind::InvalidSyntax);
    assert_decode_kind_(TokenKind::U8, b"+1", JsonDecodeKind::InvalidSyntax);
}

/// 验证数字文本本身超出 128 位载体报 `NumberOverflow`。
/// Verify text beyond the 128-bit carrier reports `NumberOverflow`.
///
/// - 目标 / Goal：`i128` 目标收到 39 位十进制（幅度超出 `u128`）报
///   `NumberOverflow`；而 39 位但仍在 `u128` 内的文本对 `i128` 目标报
///   `OutOfRange`（区分「文本载体溢出」与「装不进目标」）。
///   / A 39-digit decimal beyond `u128` reports `NumberOverflow`, while a
///   39-digit text still inside `u128` reports `OutOfRange` for `i128`.
/// - 手段 / Method：分别解码 39 个 `9` 与 `2` 后跟 38 个 `0` 的两段 wire。
///   / Decode 39 nines, then `2` followed by 38 zeros.
/// - 判定 / Criteria：前者 `Token(NumberOverflow)`，后者 `Token(OutOfRange)`。
///   / The first is `Token(NumberOverflow)`, the second `Token(OutOfRange)`.
#[test]
fn error_integer_number_overflow_() {
    let beyond_carrier = b"999999999999999999999999999999999999999";
    assert_decode_kind_(
        TokenKind::I128,
        beyond_carrier,
        JsonDecodeKind::NumberOverflow,
    );
    let inside_carrier = b"200000000000000000000000000000000000000";
    assert_decode_kind_(TokenKind::I128, inside_carrier, JsonDecodeKind::OutOfRange);
}

/// 验证浮点目标的完整 JSON number 语法与溢出处理。
/// Verify full JSON number syntax and overflow handling for float targets.
///
/// - 目标 / Goal：浮点目标接受整数/小数/指数（指数可带符号），`1e40` 超出
///   `f32` 范围、`1e400` 超出 `f64` 范围（解析为 Inf）报 `OutOfRange`；
///   `.` 后缺数字、`e` 后缺数字报 `InvalidSyntax`。
///   / Floats accept integer/fraction/exponent forms, `1e40` overflows `f32` and
///   `1e400` overflows `f64` (`OutOfRange`), and a missing fraction/exponent
///   digit reports `InvalidSyntax`.
/// - 手段 / Method：用 `f32`/`f64` parser 解码 `1e40`、`1e400`、`-2.5e-3`、
///   `1.`、`1e`、`1e+`。
///   / Decode `1e40`, `1e400`, `-2.5e-3`, `1.`, `1e` and `1e+` with float parsers.
/// - 判定 / Criteria：`1e40`/`1e400` 为 `OutOfRange`；`-2.5e-3` 解出
///   `F32(-0.0025)`；`1.`/`1e`/`1e+` 为 `InvalidSyntax`。
///   / `1e40`/`1e400` are `OutOfRange`, `-2.5e-3` yields `F32(-0.0025)`, and
///   `1.`/`1e`/`1e+` are `InvalidSyntax`.
#[test]
fn error_and_syntax_float_() {
    assert_decode_kind_(TokenKind::F32, b"1e40", JsonDecodeKind::OutOfRange);
    assert_decode_kind_(TokenKind::F64, b"1e400", JsonDecodeKind::OutOfRange);
    assert_eq!(
        decode_scalar_(TokenKind::F32, b"-2.5e-3").expect("浮点指数形式不应失败"),
        Scalar::F32(-0.0025f32)
    );
    assert_eq!(
        decode_scalar_(TokenKind::F64, b"1e308").expect("f64 大数不应失败"),
        Scalar::F64(1e308f64)
    );
    assert_decode_kind_(TokenKind::F32, b"1.", JsonDecodeKind::InvalidSyntax);
    assert_decode_kind_(TokenKind::F32, b"1e", JsonDecodeKind::InvalidSyntax);
    assert_decode_kind_(TokenKind::F32, b"1e+", JsonDecodeKind::InvalidSyntax);
}

/// 验证 `char` 目标的标量数量检查。
/// Verify the scalar-count check for `char` targets.
///
/// - 目标 / Goal：字符串必须恰好一个 Unicode 标量；空串与多标量串报
///   `InvalidChar`，单标量（含多字节 UTF-8）解码成功。
///   / The string must be exactly one Unicode scalar: empty and multi-scalar
///   strings report `InvalidChar`, single scalars (incl. multi-byte UTF-8) decode.
/// - 手段 / Method：用 `char` parser 解码 `"ab"`、`""`、`"é"`。
///   / Decode `"ab"`, `""` and `"é"` with the `char` parser.
/// - 判定 / Criteria：前两者为 `Token(InvalidChar)`，`"é"` 解出 `Char('é')`。
///   / The first two are `Token(InvalidChar)`; `"é"` yields `Char('é')`.
#[test]
fn error_char_scalar_count_() {
    assert_decode_kind_(TokenKind::Char, b"\"ab\"", JsonDecodeKind::InvalidChar);
    assert_decode_kind_(TokenKind::Char, b"\"\"", JsonDecodeKind::InvalidChar);
    assert_eq!(
        decode_scalar_(TokenKind::Char, "\"é\"".as_bytes()).expect("单标量字符不应失败"),
        Scalar::Char('é')
    );
}

/// 验证布尔字面量的匹配与语法错误。
/// Verify bool literal matching and syntax errors.
///
/// - 目标 / Goal：`true`/`false` 解码成功；拼写错误 `tru`（缺 `e`，由补入的
///   边界字节暴露）、`trux`（窗口内出现非法第 4 字节）与完全不匹配的首字节
///   `yes` 都报 `InvalidSyntax`。
///   / `true`/`false` decode; misspelling `tru` (missing `e`, exposed by the
///   appended boundary), `trux` and non-literal `yes` report `InvalidSyntax`.
/// - 手段 / Method：用 `bool` parser 解码这些 wire。
///   / Decode these wires with the `bool` parser.
/// - 判定 / Criteria：`true`/`false` 分别解出 `Bool(true)`/`Bool(false)`；
///   其余为 `Token(InvalidSyntax)`。
///   / `true`/`false` yield `Bool(true)`/`Bool(false)`; the rest are
///   `Token(InvalidSyntax)`.
#[test]
fn error_bool_literal_() {
    assert_eq!(
        decode_scalar_(TokenKind::Bool, b"true").expect("true 不应失败"),
        Scalar::Bool(true)
    );
    assert_eq!(
        decode_scalar_(TokenKind::Bool, b"false").expect("false 不应失败"),
        Scalar::Bool(false)
    );
    assert_decode_kind_(TokenKind::Bool, b"tru", JsonDecodeKind::InvalidSyntax);
    assert_decode_kind_(TokenKind::Bool, b"trux", JsonDecodeKind::InvalidSyntax);
    assert_decode_kind_(TokenKind::Bool, b"yes", JsonDecodeKind::InvalidSyntax);
}

/// 验证 1 字节窗口下输入截断报 `UnexpectedEof`。
/// Verify truncated input reports `UnexpectedEof` across 1-byte windows.
///
/// - 目标 / Goal：数字 token 缺少结束边界时不能被判定完成，驱动在 EOF 处按
///   契约合成 `UnexpectedEof`；`true` 缺最后一个字节同理。
///   / A number token without its boundary cannot complete, so the driver
///   synthesises `UnexpectedEof` at EOF; `tru` behaves the same.
/// - 手段 / Method：用不补边界的 raw 解码解 `12`（u8）、`tru`（bool）。
///   / Decode `12` (u8) and `tru` (bool) without appending a boundary.
/// - 判定 / Criteria：两者错误类别为 `Token(UnexpectedEof)`，`read() == 0`。
///   / Both report `Token(UnexpectedEof)` with `read() == 0`.
#[test]
fn error_truncated_() {
    for (kind, bytes) in [(TokenKind::U8, b"12".as_slice()), (TokenKind::Bool, b"tru")] {
        match decode_scalar_raw_(kind, bytes) {
            Err(DecodeFailure::Machine(error)) => {
                assert_eq!(
                    error.kind(),
                    JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof),
                    "{kind:?} 截断错误类别不符"
                );
                assert_eq!(error.read(), 0usize);
            }
            other => panic!("期望 {kind:?} 解出 UnexpectedEof，实际 {other:?}"),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 错误偏移契约
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证标量解码错误携带的绝对偏移落在 token 结束 / 失败位置。
/// Verify scalar decode errors carry the absolute offset at the token end or
/// failure position.
///
/// - 目标 / Goal：`OutOfRange`（`-300`、`1e40`）与 `InvalidChar`（`"ab"`）的
///   `sum()` 是已完成解析的 token 末尾（数字/字符串 4 字节）；`InvalidSyntax`
///   （`trux`）的 `sum()` 是非法字节位置（第 4 字节，0-based 3）。
///   / `sum()` for `OutOfRange` (`-300`, `1e40`) and `InvalidChar` (`"ab"`) is
///   the end of the parsed token (4 bytes); for `InvalidSyntax` (`trux`) it is
///   the illegal byte position (0-based 3).
/// - 手段 / Method：1 字节窗口同步解码这四段 wire，读取错误 `sum()`。
///   / Decode the four wires through 1-byte windows and read `sum()`.
/// - 判定 / Criteria：`sum()` 分别等于 4、4、4、3。
///   / `sum()` equals 4, 4, 4 and 3 respectively.
#[test]
fn error_offsets_() {
    let cases = [
        (TokenKind::U8, b"-300".as_slice(), 4usize),
        (TokenKind::F32, b"1e40", 4usize),
        (TokenKind::Char, b"\"ab\"", 4usize),
        (TokenKind::Bool, b"trux", 3usize),
    ];
    for (kind, wire, expected_sum) in cases {
        match decode_scalar_(kind, wire) {
            Err(DecodeFailure::Machine(error)) => {
                assert_eq!(error.sum(), expected_sum, "{kind:?} 错误偏移不符");
            }
            other => panic!("期望 {kind:?} 解码失败，实际 {other:?}"),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码错误：NaN / ±Inf
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 NaN / ±Inf 编码报 `UnsupportedFloat`。
/// Verify encoding NaN / ±Inf reports `UnsupportedFloat`.
///
/// - 目标 / Goal：JSON 没有 NaN/Inf 字面量，`f32`/`f64` 的非有限值编码必须在
///   写出任何数字字节之前报 `UnsupportedFloat`，而不是静默写出非法文本。
///   / JSON has no NaN/Inf literals, so non-finite `f32`/`f64` must report
///   `UnsupportedFloat` instead of writing invalid text.
/// - 手段 / Method：对 `f32` 的 NaN/±Inf 与 `f64` 的 NaN/Inf 做 1 字节窗口同步
///   编码。
///   / Sync-encode `f32` NaN/±Inf and `f64` NaN/Inf through a 1-byte window.
/// - 判定 / Criteria：五次编码都返回 `Err`，`kind() == UnsupportedFloat`。
///   / All five return `Err` with `kind() == UnsupportedFloat`.
#[test]
fn error_encode_unsupported_float_() {
    let cases = [
        Scalar::F32(f32::NAN),
        Scalar::F32(f32::INFINITY),
        Scalar::F32(f32::NEG_INFINITY),
        Scalar::F64(f64::NAN),
        Scalar::F64(f64::INFINITY),
    ];
    for value in cases {
        match encode_scalar_(&value) {
            Err(error) => assert_eq!(error.kind(), JsonEncodeKind::UnsupportedFloat),
            Ok(wire) => panic!("{value:?} 编码应报 UnsupportedFloat，实际写出 {wire:?}"),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 真实异步驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证真实异步编解码与同步完全一致。
/// Verify real async encode/decode matches the sync path exactly.
///
/// - 目标 / Goal：同一产品机在 `abs_buff` 异步设备（1 字节 demand）下对代表性
///   标量（`u8`、`u128::MAX`、`i128::MIN`、`f32`、`f64`、`bool`、`char`、`()`）
///   产出与同步一致的字节和输出。
///   / The same product machines produce identical bytes and output on `abs_buff`
///   devices for representative scalars.
/// - 手段 / Method：先取同步 wire，再跑异步编码与异步解码。
///   / Take the sync wire, then run async encode and async decode.
/// - 判定 / Criteria：异步编码字节 == 同步字节；异步解码输出 == 同步输出 == 样本。
///   / Async encode equals sync bytes; async decode equals sync output and the
///   sample.
#[test]
fn async_matches_sync_() {
    let cases = [
        Scalar::U8(200u8),
        Scalar::U128(u128::MAX),
        Scalar::I128(i128::MIN),
        Scalar::F32(1.5f32),
        Scalar::F64(0.1f64),
        Scalar::Bool(false),
        Scalar::Char('é'),
        Scalar::Unit,
    ];
    for value in cases {
        let kind = value.kind_();
        let sync_wire = encode_scalar_(&value).expect("同步编码不应失败");
        let async_wire = encode_scalar_async_(&value).expect("异步编码不应失败");
        assert_eq!(async_wire, sync_wire, "{value:?} 异步编码与同步不一致");
        let sync_decoded = decode_scalar_(kind, &sync_wire).expect("同步解码不应失败");
        let async_decoded = decode_scalar_async_(kind, &sync_wire).expect("异步解码不应失败");
        assert_eq!(
            async_decoded, sync_decoded,
            "{value:?} 异步解码与同步不一致"
        );
        assert_eq!(async_decoded, value, "{value:?} 异步往返不一致");
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// leaf Option / Vec<Option<T>> 的 null 分派
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 leaf `Option<T>` 在 `OptionRepr::Null` 下对新标量种类生效。
/// Verify leaf `Option<T>` with `OptionRepr::Null` for new scalar kinds.
///
/// - 目标 / Goal：`Option<u8>` / `Option<bool>` / `Option<char>` 的显式 `null`
///   解码为 `None`，正常值解码为 `Some`；`ValueRef::Null` 的 kind 仍是目标
///   类型信息。
///   / Explicit `null` decodes to `None` and values to `Some` for
///   `Option<u8>`/`Option<bool>`/`Option<char>`; the `ValueRef::Null` event still
///   carries the target kind.
/// - 手段 / Method：用 `option_null_config_()` 对三种 kind 各解 `null` 与一个
///   正常值（1 字节窗口）。
///   / With `option_null_config_()`, decode `null` and one value per kind.
/// - 判定 / Criteria：`null` 得 `Ok(None)`，正常值得 `Ok(Some(...))` 且值精确。
///   / `null` gives `Ok(None)`; values give `Ok(Some(...))` with exact payload.
#[test]
fn option_repr_null_leaf_() {
    let config = option_null_config_();
    let cases = [
        (TokenKind::U8, b"7".as_slice(), Scalar::U8(7u8)),
        (TokenKind::Bool, b"true", Scalar::Bool(true)),
        (TokenKind::Char, "\"é\"".as_bytes(), Scalar::Char('é')),
    ];
    for (kind, wire, expected) in cases {
        assert_eq!(
            decode_sync_generic_(OptionalParser::new_(kind), &bounded_(wire), &config)
                .expect("有值 Option 不应失败"),
            Some(expected),
            "{kind:?} 有值 Option 不符"
        );
        assert_eq!(
            decode_sync_generic_(OptionalParser::new_(kind), b"null", &config)
                .expect("null Option 不应失败"),
            None,
            "{kind:?} null Option 应为 None"
        );
    }
}

/// 验证 `Vec<Option<T>>` 的 `allow_null` 元素分派对新型标量生效。
/// Verify `allow_null` element dispatch for `Vec<Option<T>>` with new scalars.
///
/// - 目标 / Goal：`[1,null,2]` 解成 `Vec<Option<u8>>` 的
///   `Some(1)/None/Some(2)`；`[true,null,false]` 解成 `Vec<Option<bool>>`；
///   `["a",null]` 解成 `Vec<Option<char>>`。
///   / `[1,null,2]` yields `Some(1)/None/Some(2)` for `Vec<Option<u8>>`, and the
///   same holds for bool and char element kinds.
/// - 手段 / Method：用 `allow_null=true` 的 `OptionalElemsParser` 做 1 字节窗口
///   同步解码。
///   / Decode through 1-byte windows with `OptionalElemsParser`.
/// - 判定 / Criteria：输出与手写期望逐项相等。
///   / The output equals the hand-written expectation element by element.
#[test]
fn vec_option_elements_allow_null_() {
    /// 单个用例：(元素 kind, wire, 期望输出)。
    type Case<'a> = (TokenKind, &'a [u8], Vec<Option<Scalar>>);

    let config = compact_config_();
    let cases: Vec<Case<'_>> = vec![
        (
            TokenKind::U8,
            b"[1,null,2]",
            vec![Some(Scalar::U8(1u8)), None, Some(Scalar::U8(2u8))],
        ),
        (
            TokenKind::Bool,
            b"[true,null,false]",
            vec![Some(Scalar::Bool(true)), None, Some(Scalar::Bool(false))],
        ),
        (
            TokenKind::Char,
            "[\"a\",null]".as_bytes(),
            vec![Some(Scalar::Char('a')), None],
        ),
    ];
    for (kind, wire, expected) in cases {
        let decoded =
            decode_sync_generic_(OptionalElemsParser::new_(kind), &bounded_(wire), &config)
                .expect("Vec<Option<T>> 解码不应失败");
        assert_eq!(decoded, expected, "{kind:?} 元素位置 null 分派不符");
    }
}
