//! MP 消息层 P1 标量叶子 codec 的集成测试：1 字节窗口同步驱动 + 真实异步驱动。
//!
//! 用最小的「单叶子 parser/generator」直接驱动 `MpMessageDecoder` /
//! `MpMessageEncoder`：
//!
//! * 解码 parser：`start → NeedValue{kind}`，`on_event` 收到 `Value` 后
//!   `Done`，`finish` 返回 owned [`Scalar`]；
//! * 编码 generator：`next → WriteValue{kind, value}`，收到 `EncodeAck::Value`
//!   后 `Done`；
//! * 同步路径：1 字节输出窗口编码 + 1 字节输入窗口（`BufReader` capacity = 1）
//!   解码，覆盖全部标量类型的往返、精确 wire 字节与错误定位；
//! * 真实异步路径：`abs_buff` 设备（1 字节 demand）编码/解码代表性类型，断言
//!   字节与结果和同步完全一致；
//! * `OptionRepr::Null` 与 `NeedElemOrEnd { allow_null: true }` 对新 kind 的
//!   生效验证（`Vec<Option<T>>` 元素同样是 `Value { kind, Null }`）。
//!
//! 测试文件允许 `std` 与异步写侧的 `MaybeUninit` unsafe（沿用基线 driver，
//! 注释说明来源）。

use core::{fmt, mem::MaybeUninit, ops::DerefMut, ptr::slice_from_raw_parts_mut};
use std::io::{BufRead, BufReader};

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
use mp_denco::{
    MpDecodeKind, MpEncodeError,
    message::{
        MpDecodeState, MpEncodeState, MpFormatConfig, MpMessageDecodeError, MpMessageDecodeKind,
        MpMessageDecoder, MpMessageEncoder,
    },
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// owned 标量 / 最小 parser 与 generator
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 测试用 owned 标量：每个 `TokenKind` 一个变体，外加 leaf `Option` 的 null。
#[derive(Clone, Debug, PartialEq)]
enum Scalar {
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    I128(i128),
    F32(f32),
    F64(f64),
    Bool(bool),
    Char(char),
    Unit,
    /// leaf `Option<T>` 的显式 null（`Value { kind: T, value: Null }`）。
    Null,
}

/// 把事件里的 `ValueRef` 按 kind 转成 owned [`Scalar`]。
fn scalar_from_event_(kind: TokenKind, value: ValueRef<'_>) -> Scalar {
    match value {
        ValueRef::Null if kind == TokenKind::Unit => Scalar::Unit,
        ValueRef::Null => Scalar::Null,
        ValueRef::U8(value) => Scalar::U8(value),
        ValueRef::U16(value) => Scalar::U16(value),
        ValueRef::U32(value) => Scalar::U32(value),
        ValueRef::U64(value) => Scalar::U64(value),
        ValueRef::U128(value) => Scalar::U128(value),
        ValueRef::I8(value) => Scalar::I8(value),
        ValueRef::I16(value) => Scalar::I16(value),
        ValueRef::I32(value) => Scalar::I32(value),
        ValueRef::I64(value) => Scalar::I64(value),
        ValueRef::I128(value) => Scalar::I128(value),
        ValueRef::F32(value) => Scalar::F32(value),
        ValueRef::F64(value) => Scalar::F64(value),
        ValueRef::Bool(value) => Scalar::Bool(value),
        ValueRef::Char(value) => Scalar::Char(value),
        ValueRef::String(_) | ValueRef::Bytes(_) => Scalar::Unit,
    }
}

/// 按 bit pattern 比较两个标量（浮点 NaN 也要求 bit 相同）。
fn scalar_eq_(left: &Scalar, right: &Scalar) -> bool {
    match (left, right) {
        (Scalar::F32(left), Scalar::F32(right)) => left.to_bits() == right.to_bits(),
        (Scalar::F64(left), Scalar::F64(right)) => left.to_bits() == right.to_bits(),
        _ => left == right,
    }
}

/// 最小单叶子解码 parser：只接受一个 `Value` 事件。
struct LeafParser {
    kind_: TokenKind,
    value_: Option<Scalar>,
}

impl LeafParser {
    fn new_(kind: TokenKind) -> Self {
        LeafParser {
            kind_: kind,
            value_: None,
        }
    }
}

impl TrMessageDecoder for LeafParser {
    type Output = Scalar;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue { kind: self.kind_ }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value { kind, value } => {
                if kind != self.kind_ {
                    return Err(TrMessageError::WrongType);
                }
                self.value_ = Some(scalar_from_event_(kind, value));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.value_.take() {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

/// 最小单叶子编码 generator：只写一个 `WriteValue`。
struct LeafGen<'v> {
    kind_: TokenKind,
    value_: EncodeValue<'v>,
    done_: bool,
}

impl<'v> LeafGen<'v> {
    fn new_(kind: TokenKind, value: EncodeValue<'v>) -> Self {
        LeafGen {
            kind_: kind,
            value_: value,
            done_: false,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for LeafGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.done_ {
            EncodeAction::Done
        } else {
            EncodeAction::WriteValue {
                kind: self.kind_,
                value: self.value_.clone(),
            }
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if ack == EncodeAck::Value {
            self.done_ = true;
        }
    }
}

/// 固定长度序列的解码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SeqPhase {
    Start,
    Elements,
    Done,
}

/// 最小序列解码 parser：`NeedSeqBegin → NeedElemOrEnd{kind, allow_null} → Done`。
///
/// 用于验证 `allow_null: true`（`Vec<Option<T>>`）对所有新 kind 生效。
struct SeqParser {
    kind_: TokenKind,
    allow_null_: bool,
    values_: Vec<Scalar>,
    phase_: SeqPhase,
}

impl SeqParser {
    fn new_(kind: TokenKind, allow_null: bool) -> Self {
        SeqParser {
            kind_: kind,
            allow_null_: allow_null,
            values_: Vec::new(),
            phase_: SeqPhase::Start,
        }
    }
}

impl TrMessageDecoder for SeqParser {
    type Output = Vec<Scalar>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.phase_, event) {
            (SeqPhase::Start, TokenEvent::SeqBegin { .. }) => {
                self.phase_ = SeqPhase::Elements;
                Ok(self.element_action_())
            }
            (SeqPhase::Elements, TokenEvent::Value { kind, value }) => {
                if kind != self.kind_ {
                    return Err(TrMessageError::WrongType);
                }
                self.values_.push(scalar_from_event_(kind, value));
                Ok(self.element_action_())
            }
            (SeqPhase::Elements, TokenEvent::SeqEnd) => {
                self.phase_ = SeqPhase::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        if self.phase_ == SeqPhase::Done {
            Ok(self.values_)
        } else {
            Err(self)
        }
    }
}

impl SeqParser {
    /// 元素位置的动作。
    fn element_action_(&self) -> DecodeAction {
        DecodeAction::NeedElemOrEnd {
            elem: ElemKind::Value(self.kind_),
            allow_null: self.allow_null_,
        }
    }
}

/// 最小序列编码 generator：`WriteSeqBegin` + 若干 `WriteValue` + `WriteSeqEnd`。
struct SeqGen<'v> {
    kind_: TokenKind,
    values_: Vec<EncodeValue<'v>>,
    index_: usize,
    phase_: SeqPhase,
}

impl<'v> SeqGen<'v> {
    fn new_(kind: TokenKind, values: Vec<EncodeValue<'v>>) -> Self {
        SeqGen {
            kind_: kind,
            values_: values,
            index_: 0usize,
            phase_: SeqPhase::Start,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for SeqGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.phase_ {
            SeqPhase::Start => EncodeAction::WriteSeqBegin {
                count: self.values_.len(),
            },
            SeqPhase::Elements if self.index_ < self.values_.len() => EncodeAction::WriteValue {
                kind: self.kind_,
                value: self.values_[self.index_].clone(),
            },
            SeqPhase::Elements => EncodeAction::WriteSeqEnd,
            SeqPhase::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match ack {
            EncodeAck::SeqBegin => self.phase_ = SeqPhase::Elements,
            EncodeAck::Value => self.index_ += 1usize,
            EncodeAck::SeqEnd => self.phase_ = SeqPhase::Done,
            _ => {}
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 同步驱动（1 字节窗口）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 同步解码错误：状态机错误与设备/契约错误分开。
#[derive(Debug)]
enum DecodeFailure {
    Machine(MpMessageDecodeError),
    /// 设备错误：测试只把它转成 `expect` 的 Debug 输出，字段本身不再单独读取。
    Io(#[allow(dead_code)] std::io::Error),
    Contract,
}

/// 1 字节输出窗口同步编码（通用 generator）。
fn encode_sync_generic_<'v, G: TrMessageEncoder<'v>>(
    generator: &mut G,
    config: &MpFormatConfig,
) -> Result<Vec<u8>, MpEncodeError> {
    let mut state = MpEncodeState::new();
    let mut machine = MpMessageEncoder::new(generator, &mut state, config);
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

/// 1 字节输入窗口同步解码（通用 parser）。
///
/// EOF 视为 token 层截断：按驱动语义合成
/// `MpMessageDecodeKind::Token(UnexpectedEof)`，偏移为已消费字节数。
fn decode_sync_generic_<P: TrMessageDecoder>(
    mut parser: P,
    bytes: &[u8],
    config: &MpFormatConfig,
) -> Result<P::Output, DecodeFailure> {
    let mut state = MpDecodeState::new();
    let mut reader = BufReader::with_capacity(1usize, bytes);
    let mut consumed = 0usize;
    let outcome: Result<(), DecodeFailure> = {
        let mut machine = MpMessageDecoder::new(&mut parser, &mut state, config);
        loop {
            let window = reader.fill_buf().map_err(DecodeFailure::Io)?;
            if window.is_empty() {
                break Err(DecodeFailure::Machine(MpMessageDecodeError::new(
                    MpMessageDecodeKind::Token(MpDecodeKind::UnexpectedEof),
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

/// 同步编码一个标量叶子，返回 MP 字节（1 字节输出窗口）。
fn encode_scalar_(kind: TokenKind, value: EncodeValue<'static>) -> Result<Vec<u8>, MpEncodeError> {
    let mut generator = LeafGen::new_(kind, value);
    encode_sync_generic_(&mut generator, &MpFormatConfig::map_tag_default())
}

/// 同步解码一个标量叶子（1 字节输入窗口，默认 `OptionRepr::Absent`）。
fn decode_scalar_(kind: TokenKind, bytes: &[u8]) -> Result<Scalar, DecodeFailure> {
    decode_sync_generic_(
        LeafParser::new_(kind),
        bytes,
        &MpFormatConfig::map_tag_default(),
    )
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 真实异步驱动（abs_buff，1 字节 demand）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 通用异步编码核心（1 字节 demand）。
async fn encode_async_generic_<'v, G, W, C>(
    generator: &mut G,
    config: &MpFormatConfig,
    writer: &mut W,
    cancel: C,
) -> Result<usize, String>
where
    G: TrMessageEncoder<'v>,
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
    <W as TrBuffTryWrite<u8>>::Err: fmt::Display,
{
    let mut state = MpEncodeState::new();
    let mut machine = MpMessageEncoder::new(generator, &mut state, config);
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

/// 通用异步解码核心（1 字节 demand）。
async fn decode_async_generic_<P: TrMessageDecoder, R, C>(
    parser: &mut P,
    config: &MpFormatConfig,
    reader: &mut R,
    cancel: C,
) -> Result<(), String>
where
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
    <R as TrBuffTryRead<u8>>::Err: fmt::Display,
{
    let mut state = MpDecodeState::new();
    let mut machine = MpMessageDecoder::new(parser, &mut state, config);
    let mut st = machine
        .status()
        .map_err(|error| format!("异步解码状态机错误：{error}"))?;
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
                            break 'drive Err(String::from("异步解码窗口契约失败"));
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
                            break 'drive Err(String::from("异步解码窗口契约失败"));
                        }
                        let _ = manual.commit(read);
                        break 'drive Err(format!("异步解码失败：{error}"));
                    }
                }
            }
            if fed > 0usize
                && consumed == 0usize
                && matches!(st, DecodeMachineStatus::Progress { .. })
            {
                break 'drive Err(String::from("异步解码窗口契约失败"));
            }
        }
        if let Some(error) = x.pick_right()
            && error.err_tag().should_terminate()
            && matches!(st, DecodeMachineStatus::Progress { .. })
        {
            break 'drive Err(format!("异步解码设备错误：{error:?}"));
        }
    }
}

/// 真实异步编码（1 字节 demand，输出到 512 字节缓冲）。
fn encode_async_scalar_(kind: TokenKind, value: EncodeValue<'static>) -> Result<Vec<u8>, String> {
    let mut generator = LeafGen::new_(kind, value);
    let mut buf = [0u8; 512usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(encode_async_generic_(
        &mut generator,
        &MpFormatConfig::map_tag_default(),
        &mut writer,
        NonCancellableToken::new(),
    ))?;
    Ok(buf[..sum].to_vec())
}

/// 真实异步解码（1 字节 demand）。
fn decode_async_scalar_(kind: TokenKind, bytes: &[u8]) -> Result<Scalar, String> {
    let mut parser = LeafParser::new_(kind);
    let mut reader = SliceBuffRead::new(bytes);
    block_on_(decode_async_generic_(
        &mut parser,
        &MpFormatConfig::map_tag_default(),
        &mut reader,
        NonCancellableToken::new(),
    ))?;
    parser.finish().map_err(|_| String::from("协议未完成"))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试辅助
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 断言同步解码得到指定的 token 层错误 kind 与绝对 `sum` 偏移。
fn assert_token_error_(kind: TokenKind, bytes: &[u8], expected: MpDecodeKind, expected_sum: usize) {
    match decode_scalar_(kind, bytes) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(error.kind(), MpMessageDecodeKind::Token(expected));
            assert_eq!(error.sum(), expected_sum);
        }
        other => panic!("期望 token 错误 {expected:?}，实际 {other:?}"),
    }
}

/// `i128` 的 bin16 期望 wire（显式 `0xc4 0x10` + 补码大端 16 字节）。
fn i128_wire_(value: i128) -> Vec<u8> {
    let mut bytes = vec![0xc4u8, 0x10u8];
    bytes.extend_from_slice(&value.to_be_bytes());
    bytes
}

/// 全部标量类型的同步往返样本：`(kind, 编码值, 解码后的 owned 值)`。
fn roundtrip_cases_() -> Vec<(TokenKind, EncodeValue<'static>, Scalar)> {
    vec![
        (TokenKind::U8, EncodeValue::U8(0u8), Scalar::U8(0u8)),
        (TokenKind::U8, EncodeValue::U8(127u8), Scalar::U8(127u8)),
        (TokenKind::U8, EncodeValue::U8(128u8), Scalar::U8(128u8)),
        (TokenKind::U8, EncodeValue::U8(200u8), Scalar::U8(200u8)),
        (TokenKind::U8, EncodeValue::U8(255u8), Scalar::U8(255u8)),
        (TokenKind::U16, EncodeValue::U16(0u16), Scalar::U16(0u16)),
        (
            TokenKind::U16,
            EncodeValue::U16(255u16),
            Scalar::U16(255u16),
        ),
        (
            TokenKind::U16,
            EncodeValue::U16(256u16),
            Scalar::U16(256u16),
        ),
        (
            TokenKind::U16,
            EncodeValue::U16(u16::MAX),
            Scalar::U16(u16::MAX),
        ),
        (TokenKind::U32, EncodeValue::U32(0u32), Scalar::U32(0u32)),
        (
            TokenKind::U32,
            EncodeValue::U32(65_536u32),
            Scalar::U32(65_536u32),
        ),
        (
            TokenKind::U32,
            EncodeValue::U32(u32::MAX),
            Scalar::U32(u32::MAX),
        ),
        (TokenKind::U64, EncodeValue::U64(0u64), Scalar::U64(0u64)),
        (
            TokenKind::U64,
            EncodeValue::U64(0x0123_4567_89ab_cdefu64),
            Scalar::U64(0x0123_4567_89ab_cdefu64),
        ),
        (
            TokenKind::U64,
            EncodeValue::U64(u64::MAX),
            Scalar::U64(u64::MAX),
        ),
        (
            TokenKind::U128,
            EncodeValue::U128(0u128),
            Scalar::U128(0u128),
        ),
        (
            TokenKind::U128,
            EncodeValue::U128(1u128),
            Scalar::U128(1u128),
        ),
        (
            TokenKind::U128,
            EncodeValue::U128(1u128 << 127usize),
            Scalar::U128(1u128 << 127usize),
        ),
        (
            TokenKind::U128,
            EncodeValue::U128(u128::MAX),
            Scalar::U128(u128::MAX),
        ),
        (TokenKind::I8, EncodeValue::I8(-128i8), Scalar::I8(-128i8)),
        (TokenKind::I8, EncodeValue::I8(-33i8), Scalar::I8(-33i8)),
        (TokenKind::I8, EncodeValue::I8(-32i8), Scalar::I8(-32i8)),
        (TokenKind::I8, EncodeValue::I8(-1i8), Scalar::I8(-1i8)),
        (TokenKind::I8, EncodeValue::I8(0i8), Scalar::I8(0i8)),
        (TokenKind::I8, EncodeValue::I8(127i8), Scalar::I8(127i8)),
        (
            TokenKind::I16,
            EncodeValue::I16(i16::MIN),
            Scalar::I16(i16::MIN),
        ),
        (
            TokenKind::I16,
            EncodeValue::I16(-129i16),
            Scalar::I16(-129i16),
        ),
        (
            TokenKind::I16,
            EncodeValue::I16(128i16),
            Scalar::I16(128i16),
        ),
        (
            TokenKind::I16,
            EncodeValue::I16(i16::MAX),
            Scalar::I16(i16::MAX),
        ),
        (
            TokenKind::I32,
            EncodeValue::I32(i32::MIN),
            Scalar::I32(i32::MIN),
        ),
        (
            TokenKind::I32,
            EncodeValue::I32(32_768i32),
            Scalar::I32(32_768i32),
        ),
        (
            TokenKind::I32,
            EncodeValue::I32(i32::MAX),
            Scalar::I32(i32::MAX),
        ),
        (
            TokenKind::I64,
            EncodeValue::I64(i64::MIN),
            Scalar::I64(i64::MIN),
        ),
        (
            TokenKind::I64,
            EncodeValue::I64(2_147_483_648i64),
            Scalar::I64(2_147_483_648i64),
        ),
        (
            TokenKind::I64,
            EncodeValue::I64(i64::MAX),
            Scalar::I64(i64::MAX),
        ),
        (
            TokenKind::I128,
            EncodeValue::I128(i128::MIN),
            Scalar::I128(i128::MIN),
        ),
        (
            TokenKind::I128,
            EncodeValue::I128(i128::MAX),
            Scalar::I128(i128::MAX),
        ),
        (
            TokenKind::I128,
            EncodeValue::I128(-1i128),
            Scalar::I128(-1i128),
        ),
        (
            TokenKind::I128,
            EncodeValue::I128(0i128),
            Scalar::I128(0i128),
        ),
        (
            TokenKind::I128,
            EncodeValue::I128(1i128),
            Scalar::I128(1i128),
        ),
        (
            TokenKind::F32,
            EncodeValue::F32(1.5f32),
            Scalar::F32(1.5f32),
        ),
        (
            TokenKind::F32,
            EncodeValue::F32(-0.0f32),
            Scalar::F32(-0.0f32),
        ),
        (
            TokenKind::F32,
            EncodeValue::F32(f32::MIN),
            Scalar::F32(f32::MIN),
        ),
        (
            TokenKind::F32,
            EncodeValue::F32(f32::MAX),
            Scalar::F32(f32::MAX),
        ),
        (
            TokenKind::F32,
            EncodeValue::F32(f32::INFINITY),
            Scalar::F32(f32::INFINITY),
        ),
        (
            TokenKind::F32,
            EncodeValue::F32(f32::NEG_INFINITY),
            Scalar::F32(f32::NEG_INFINITY),
        ),
        (
            TokenKind::F32,
            EncodeValue::F32(f32::from_bits(0x0000_0001u32)),
            Scalar::F32(f32::from_bits(0x0000_0001u32)),
        ),
        (
            TokenKind::F32,
            EncodeValue::F32(f32::from_bits(0x7fc0_1234u32)),
            Scalar::F32(f32::from_bits(0x7fc0_1234u32)),
        ),
        (
            TokenKind::F64,
            EncodeValue::F64(1.5f64),
            Scalar::F64(1.5f64),
        ),
        (
            TokenKind::F64,
            EncodeValue::F64(-0.0f64),
            Scalar::F64(-0.0f64),
        ),
        (
            TokenKind::F64,
            EncodeValue::F64(f64::MAX),
            Scalar::F64(f64::MAX),
        ),
        (
            TokenKind::F64,
            EncodeValue::F64(f64::INFINITY),
            Scalar::F64(f64::INFINITY),
        ),
        (
            TokenKind::F64,
            EncodeValue::F64(f64::from_bits(0x0000_0000_0000_0001u64)),
            Scalar::F64(f64::from_bits(0x0000_0000_0000_0001u64)),
        ),
        (
            TokenKind::F64,
            EncodeValue::F64(f64::from_bits(0x7ff8_0000_0000_0001u64)),
            Scalar::F64(f64::from_bits(0x7ff8_0000_0000_0001u64)),
        ),
        (TokenKind::Bool, EncodeValue::Bool(true), Scalar::Bool(true)),
        (
            TokenKind::Bool,
            EncodeValue::Bool(false),
            Scalar::Bool(false),
        ),
        (TokenKind::Char, EncodeValue::Char('a'), Scalar::Char('a')),
        (TokenKind::Char, EncodeValue::Char('é'), Scalar::Char('é')),
        (TokenKind::Char, EncodeValue::Char('中'), Scalar::Char('中')),
        (TokenKind::Char, EncodeValue::Char('😀'), Scalar::Char('😀')),
        (TokenKind::Unit, EncodeValue::Null, Scalar::Unit),
    ]
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：往返 / wire / 宽 tag 解码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证全部标量类型在 1 字节窗口下的同步往返。
/// Verify sync round-trips for every scalar type through a one-byte window.
///
/// - 目标 / Goal：每个 `TokenKind`（u8..u128、i8..i128、f32/f64、bool、char、
///   unit）编码后再解码都得到原值，含极值、NaN/±Inf/次正规与多字节 UTF-8 char。
///   / Every `TokenKind` (u8..u128, i8..i128, f32/f64, bool, char, unit)
///   round-trips, including extremes, NaN/±Inf/subnormal and multi-byte chars.
/// - 手段 / Method：用最小 generator 经 1 字节输出窗口编码，再用最小 parser 经
///   1 字节输入窗口（`BufReader` capacity = 1）解码。
///   / Encode with the minimal generator through a 1-byte output window, then
///   decode with the minimal parser through a 1-byte input window.
/// - 判定 / Criteria：解码结果与样本值按 bit pattern 相等（浮点 NaN 要求 bit 相同）。
///   / The decoded value equals the sample (NaN compared by bit pattern).
#[test]
fn sync_scalar_roundtrip_() {
    for (kind, value, expected) in roundtrip_cases_() {
        let bytes = encode_scalar_(kind, value).expect("同步编码不应失败");
        let decoded = decode_scalar_(kind, &bytes).expect("同步解码不应失败");
        assert!(
            scalar_eq_(&decoded, &expected),
            "{kind:?} 往返失败：期望 {expected:?}，实际 {decoded:?}（wire {bytes:02x?}）"
        );
    }
}

/// 验证代表性标量的精确 wire 字节。
/// Verify exact wire bytes for representative scalars.
///
/// - 目标 / Goal：编码采用 MP 最小表示——u8/u16/u32/u64 用 fixint/uint 最小形态，
///   i8..i64 用 positive/negative fixint + int8/16/32/64，`u128`/`i128` 固定
///   `bin8(16)` 大端（i128 为补码），f32/f64 固定 0xca/0xcb，bool 单字节，char
///   单标量 str，unit nil。
///   / Encoding uses MP minimal forms: fixint/uint for unsigned, positive/negative
///   fixint plus int8/16/32/64 for signed, `bin8(16)` big-endian for 128-bit
///   (two's complement for i128), fixed 0xca/0xcb for floats, single-byte bool,
///   one-scalar str for char and nil for unit.
/// - 手段 / Method：逐个样本同步编码并和手写字节比较。
///   / Encode each sample synchronously and compare with hand-written bytes.
/// - 判定 / Criteria：编码字节与手写 wire 逐字节相等。
///   / Encoded bytes equal the hand-written wire byte-for-byte.
#[test]
fn wire_exact_bytes_() {
    let mut u128_max = vec![0xc4u8, 0x10u8];
    u128_max.extend_from_slice(&[0xffu8; 16usize]);
    let mut i128_min = vec![0xc4u8, 0x10u8, 0x80u8];
    i128_min.extend_from_slice(&[0x00u8; 15usize]);
    let mut i128_max = vec![0xc4u8, 0x10u8, 0x7fu8];
    i128_max.extend_from_slice(&[0xffu8; 15usize]);
    let i64_max = vec![0xd3u8, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
    let i64_min = vec![0xd3u8, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    let cases: Vec<(TokenKind, EncodeValue<'_>, Vec<u8>)> = vec![
        (TokenKind::U8, EncodeValue::U8(0u8), vec![0x00u8]),
        (TokenKind::U8, EncodeValue::U8(127u8), vec![0x7fu8]),
        (TokenKind::U8, EncodeValue::U8(200u8), vec![0xccu8, 0xc8u8]),
        (
            TokenKind::U16,
            EncodeValue::U16(256u16),
            vec![0xcdu8, 0x01u8, 0x00u8],
        ),
        (
            TokenKind::U32,
            EncodeValue::U32(65_536u32),
            vec![0xceu8, 0x00u8, 0x01u8, 0x00u8, 0x00u8],
        ),
        (
            TokenKind::U64,
            EncodeValue::U64(300u64),
            vec![0xcdu8, 0x01u8, 0x2cu8],
        ),
        (TokenKind::U128, EncodeValue::U128(u128::MAX), u128_max),
        (TokenKind::I8, EncodeValue::I8(127i8), vec![0x7fu8]),
        (TokenKind::I8, EncodeValue::I8(-1i8), vec![0xffu8]),
        (TokenKind::I8, EncodeValue::I8(-32i8), vec![0xe0u8]),
        (TokenKind::I8, EncodeValue::I8(-33i8), vec![0xd0u8, 0xdfu8]),
        (
            TokenKind::I16,
            EncodeValue::I16(-129i16),
            vec![0xd1u8, 0xffu8, 0x7fu8],
        ),
        (
            TokenKind::I64,
            EncodeValue::I64(128i64),
            vec![0xd1u8, 0x00u8, 0x80u8],
        ),
        (TokenKind::I64, EncodeValue::I64(i64::MAX), i64_max),
        (TokenKind::I64, EncodeValue::I64(i64::MIN), i64_min),
        (TokenKind::I128, EncodeValue::I128(i128::MIN), i128_min),
        (TokenKind::I128, EncodeValue::I128(i128::MAX), i128_max),
        (
            TokenKind::F32,
            EncodeValue::F32(1.5f32),
            vec![0xcau8, 0x3fu8, 0xc0u8, 0x00u8, 0x00u8],
        ),
        (
            TokenKind::F64,
            EncodeValue::F64(1.5f64),
            vec![
                0xcbu8, 0x3fu8, 0xf8u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8,
            ],
        ),
        (TokenKind::Bool, EncodeValue::Bool(true), vec![0xc3u8]),
        (TokenKind::Bool, EncodeValue::Bool(false), vec![0xc2u8]),
        (
            TokenKind::Char,
            EncodeValue::Char('a'),
            vec![0xa1u8, 0x61u8],
        ),
        (
            TokenKind::Char,
            EncodeValue::Char('é'),
            vec![0xa2u8, 0xc3u8, 0xa9u8],
        ),
        (
            TokenKind::Char,
            EncodeValue::Char('😀'),
            vec![0xa4u8, 0xf0u8, 0x9fu8, 0x98u8, 0x80u8],
        ),
        (TokenKind::Unit, EncodeValue::Null, vec![0xc0u8]),
    ];
    for (kind, value, expected) in cases {
        let bytes = encode_scalar_(kind, value).expect("同步编码不应失败");
        assert_eq!(bytes, expected, "{kind:?} wire 不符");
    }
}

/// 验证解码接受比目标类型更宽的整数 tag。
/// Verify decoding accepts wider integer tags than the target type.
///
/// - 目标 / Goal：u8/u16/u32 目标接受 fixint 与 uint8/16/32/64；i8..i64 目标
///   额外接受 uint tag；f32 接受 float64、f64 接受 float32；u128/i128 接受
///   bin16/bin32 头（只要长度 16）。
///   / Narrow unsigned targets accept fixint plus any uint tag, signed targets
///   also accept uint tags, f32 accepts float64 and f64 accepts float32, and
///   128-bit targets accept bin16/bin32 headers with length 16.
/// - 手段 / Method：手写更宽 tag 的 wire，用对应 kind 同步解码。
///   / Hand-write the wider-tag wire and decode it with the matching kind.
/// - 判定 / Criteria：解码结果等于目标类型的预期值；越过目标范围的形态不在本例。
///   / The decoded value equals the expected target-type value.
#[test]
fn decode_accepts_wider_tags_() {
    let mut u128_from_bin16 = vec![0xc5u8, 0x00u8, 0x10u8];
    u128_from_bin16.extend_from_slice(&7u128.to_be_bytes());
    let mut u128_from_bin32 = vec![0xc6u8, 0x00u8, 0x00u8, 0x00u8, 0x10u8];
    u128_from_bin32.extend_from_slice(&8u128.to_be_bytes());
    let mut i128_from_bin16 = vec![0xc5u8, 0x00u8, 0x10u8];
    i128_from_bin16.extend_from_slice(&(-2i128).to_be_bytes());
    let mut u64_tag_fixint = vec![0xcfu8];
    u64_tag_fixint.extend_from_slice(&100u64.to_be_bytes());
    let mut int64_tag = vec![0xd3u8];
    int64_tag.extend_from_slice(&(-258i64).to_be_bytes());
    let mut uint64_max = vec![0xcfu8];
    uint64_max.extend_from_slice(&(i64::MAX as u64).to_be_bytes());
    let mut f64_as_f32 = vec![0xcbu8];
    f64_as_f32.extend_from_slice(&1.5f64.to_be_bytes());
    let cases: Vec<(TokenKind, Vec<u8>, Scalar)> = vec![
        (TokenKind::U8, vec![0xccu8, 0x64u8], Scalar::U8(100u8)),
        (
            TokenKind::U8,
            vec![0xcdu8, 0x00u8, 0x64u8],
            Scalar::U8(100u8),
        ),
        (
            TokenKind::U8,
            vec![0xceu8, 0x00u8, 0x00u8, 0x00u8, 0x64u8],
            Scalar::U8(100u8),
        ),
        (TokenKind::U8, u64_tag_fixint, Scalar::U8(100u8)),
        (
            TokenKind::U16,
            vec![
                0xcfu8, 0x00u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8, 0x01u8, 0x00u8,
            ],
            Scalar::U16(256u16),
        ),
        (TokenKind::I8, vec![0xccu8, 0x64u8], Scalar::I8(100i8)),
        (
            TokenKind::I8,
            vec![0xd1u8, 0xffu8, 0xffu8],
            Scalar::I8(-1i8),
        ),
        (TokenKind::I16, int64_tag, Scalar::I16(-258i16)),
        (TokenKind::I64, uint64_max, Scalar::I64(i64::MAX)),
        (TokenKind::F32, f64_as_f32, Scalar::F32(1.5f32)),
        (
            TokenKind::F64,
            vec![0xcau8, 0x3fu8, 0xc0u8, 0x00u8, 0x00u8],
            Scalar::F64(1.5f64),
        ),
        (TokenKind::U128, u128_from_bin16, Scalar::U128(7u128)),
        (TokenKind::U128, u128_from_bin32, Scalar::U128(8u128)),
        (TokenKind::I128, i128_from_bin16, Scalar::I128(-2i128)),
    ];
    for (kind, bytes, expected) in cases {
        let decoded = decode_scalar_(kind, &bytes).expect("宽 tag 解码不应失败");
        assert!(
            scalar_eq_(&decoded, &expected),
            "{kind:?} 宽 tag 解码失败：期望 {expected:?}，实际 {decoded:?}"
        );
    }
}

/// 验证 f32 目标从 float64 解码时保留特殊值、拒绝超范围有限值。
/// Verify f32-from-float64 keeps special values and rejects out-of-range finite ones.
///
/// - 目标 / Goal：`0xcb` 的 1.5 精确转 f32；±Inf 保留；NaN 仍是 NaN；次正规
///   f64 下溢为 0 不算错误；超出 f32 范围的有限值报 `OutOfRange`。
///   / 1.5 converts exactly, ±Inf is preserved, NaN stays NaN, subnormal f64
///   underflows to 0 without error, and finite values beyond f32 range error.
/// - 手段 / Method：构造 `0xcb` + 各种 f64 bit pattern 的 wire，用 F32 kind 解码。
///   / Build `0xcb` plus various f64 bit patterns and decode with the F32 kind.
/// - 判定 / Criteria：前四类结果符合 IEEE 语义；`f64::MAX` 报
///   `Token(OutOfRange)`。
///   / The first cases follow IEEE semantics; `f64::MAX` reports
///   `Token(OutOfRange)`.
#[test]
fn f32_from_float64_special_values_() {
    let mut wire = vec![0xcbu8];
    wire.extend_from_slice(&1.5f64.to_be_bytes());
    assert!(scalar_eq_(
        &decode_scalar_(TokenKind::F32, &wire).expect("1.5 应可解码"),
        &Scalar::F32(1.5f32)
    ));

    let mut wire = vec![0xcbu8];
    wire.extend_from_slice(&f64::INFINITY.to_be_bytes());
    assert!(scalar_eq_(
        &decode_scalar_(TokenKind::F32, &wire).expect("Inf 应可解码"),
        &Scalar::F32(f32::INFINITY)
    ));

    let mut wire = vec![0xcbu8];
    wire.extend_from_slice(&f64::NEG_INFINITY.to_be_bytes());
    assert!(scalar_eq_(
        &decode_scalar_(TokenKind::F32, &wire).expect("-Inf 应可解码"),
        &Scalar::F32(f32::NEG_INFINITY)
    ));

    let mut wire = vec![0xcbu8];
    wire.extend_from_slice(&f64::NAN.to_be_bytes());
    match decode_scalar_(TokenKind::F32, &wire).expect("NaN 应可解码") {
        Scalar::F32(value) => assert!(value.is_nan(), "NaN 转换后应仍是 NaN"),
        other => panic!("期望 F32 NaN，实际 {other:?}"),
    }

    let mut wire = vec![0xcbu8];
    wire.extend_from_slice(&f64::from_bits(0x0000_0000_0000_0001u64).to_be_bytes());
    match decode_scalar_(TokenKind::F32, &wire).expect("次正规 f64 应可解码") {
        Scalar::F32(value) => assert!(value.is_finite(), "次正规 f64 下溢后应仍是有限值"),
        other => panic!("期望有限 f32，实际 {other:?}"),
    }

    let mut wire = vec![0xcbu8];
    wire.extend_from_slice(&f64::MAX.to_be_bytes());
    assert_token_error_(TokenKind::F32, &wire, MpDecodeKind::OutOfRange, 9usize);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：错误定位
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 u8 目标收到越界 uint16 时报 `OutOfRange` 且偏移指向数字末尾。
/// Verify u8 reports `OutOfRange` for an out-of-range uint16 at the number end.
///
/// - 目标 / Goal：`0xcd 0x01 0x2c`（300）装不进 u8，报
///   `Token(OutOfRange)`，`sum` 为数字末尾 3。
///   / `0xcd 0x01 0x2c` (300) does not fit u8: `Token(OutOfRange)` with `sum`
///   at the number end (3).
/// - 手段 / Method：1 字节窗口同步解码。
///   / Decode through the 1-byte sync window.
/// - 判定 / Criteria：kind 为 `Token(OutOfRange)`，`sum() == 3`。
///   / The kind is `Token(OutOfRange)` and `sum() == 3`.
#[test]
fn error_u8_out_of_range_() {
    assert_token_error_(
        TokenKind::U8,
        &[0xcdu8, 0x01u8, 0x2cu8],
        MpDecodeKind::OutOfRange,
        3usize,
    );
}

/// 验证 i8 目标收到越界 uint8 时报 `OutOfRange`。
/// Verify i8 reports `OutOfRange` for an out-of-range uint8.
///
/// - 目标 / Goal：`0xcc 0xc8`（200）作为 uint tag 可解析，但装不进 i8。
///   / `0xcc 0xc8` (200) parses as a uint tag but does not fit i8.
/// - 手段 / Method：1 字节窗口同步解码。
///   / Decode through the 1-byte sync window.
/// - 判定 / Criteria：kind 为 `Token(OutOfRange)`，`sum() == 2`。
///   / The kind is `Token(OutOfRange)` and `sum() == 2`.
#[test]
fn error_i8_out_of_range_() {
    assert_token_error_(
        TokenKind::I8,
        &[0xccu8, 0xc8u8],
        MpDecodeKind::OutOfRange,
        2usize,
    );
}

/// 验证 i8 目标收到越界 uint64 tag 时报 `OutOfRange`。
/// Verify i8 reports `OutOfRange` for an out-of-range uint64 tag.
///
/// - 目标 / Goal：`0xcf` + `u64::MAX` 装不进 i8，报 `OutOfRange`，`sum` 为 9。
///   / `0xcf` plus `u64::MAX` does not fit i8: `OutOfRange` with `sum` 9.
/// - 手段 / Method：构造 9 字节 wire 并同步解码。
///   / Build the 9-byte wire and decode synchronously.
/// - 判定 / Criteria：kind 为 `Token(OutOfRange)`，`sum() == 9`。
///   / The kind is `Token(OutOfRange)` and `sum() == 9`.
#[test]
fn error_i8_uint64_out_of_range_() {
    let mut bytes = vec![0xcfu8];
    bytes.extend_from_slice(&u64::MAX.to_be_bytes());
    assert_token_error_(TokenKind::I8, &bytes, MpDecodeKind::OutOfRange, 9usize);
}

/// 验证 char 目标收到多标量字符串时报 `InvalidChar`。
/// Verify char reports `InvalidChar` for a multi-scalar string.
///
/// - 目标 / Goal：`0xa2 "ab"` 形态合法但不是恰好一个标量，报
///   `Token(InvalidChar)`，`sum` 为字符串 token 结束处 3。
///   / `0xa2 "ab"` is well-formed but not exactly one scalar:
///   `Token(InvalidChar)` with `sum` at the string token end (3).
/// - 手段 / Method：1 字节窗口同步解码。
///   / Decode through the 1-byte sync window.
/// - 判定 / Criteria：kind 为 `Token(InvalidChar)`，`sum() == 3`。
///   / The kind is `Token(InvalidChar)` and `sum() == 3`.
#[test]
fn error_char_multi_scalar_() {
    assert_token_error_(
        TokenKind::Char,
        &[0xa2u8, 0x61u8, 0x62u8],
        MpDecodeKind::InvalidChar,
        3usize,
    );
}

/// 验证 char 目标收到空字符串时报 `InvalidChar`。
/// Verify char reports `InvalidChar` for an empty string.
///
/// - 目标 / Goal：`0xa0` 是空 str，不满足「恰好一个标量」。
///   / `0xa0` is an empty str and does not satisfy "exactly one scalar".
/// - 手段 / Method：1 字节窗口同步解码。
///   / Decode through the 1-byte sync window.
/// - 判定 / Criteria：kind 为 `Token(InvalidChar)`，`sum() == 1`。
///   / The kind is `Token(InvalidChar)` and `sum() == 1`.
#[test]
fn error_char_empty_() {
    assert_token_error_(
        TokenKind::Char,
        &[0xa0u8],
        MpDecodeKind::InvalidChar,
        1usize,
    );
}

/// 验证 char 目标遇到非法 UTF-8 时沿用 `InvalidUtf8`。
/// Verify char keeps reporting `InvalidUtf8` for malformed UTF-8.
///
/// - 目标 / Goal：`0xa1 0xff` 不是合法 UTF-8，报 `Token(InvalidUtf8)` 而不是
///   `InvalidChar`。
///   / `0xa1 0xff` is not valid UTF-8 and reports `Token(InvalidUtf8)`.
/// - 手段 / Method：1 字节窗口同步解码。
///   / Decode through the 1-byte sync window.
/// - 判定 / Criteria：kind 为 `Token(InvalidUtf8)`。
///   / The kind is `Token(InvalidUtf8)`.
#[test]
fn error_char_invalid_utf8_() {
    match decode_scalar_(TokenKind::Char, &[0xa1u8, 0xffu8]) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Token(MpDecodeKind::InvalidUtf8)
            );
        }
        other => panic!("期望 InvalidUtf8，实际 {other:?}"),
    }
}

/// 验证 bool 目标遇到非法 tag 时报 `InvalidTag`。
/// Verify bool reports `InvalidTag` for an illegal tag.
///
/// - 目标 / Goal：`0x00` 既不是 `0xc2` 也不是 `0xc3`，报 `Token(InvalidTag)`，
///   偏移指向该 tag 本身（0）。
///   / `0x00` is neither `0xc2` nor `0xc3`, so `Token(InvalidTag)` at the tag
///   itself (0).
/// - 手段 / Method：1 字节窗口同步解码。
///   / Decode through the 1-byte sync window.
/// - 判定 / Criteria：kind 为 `Token(InvalidTag)`，`sum() == 0`。
///   / The kind is `Token(InvalidTag)` and `sum() == 0`.
#[test]
fn error_bool_invalid_tag_() {
    assert_token_error_(TokenKind::Bool, &[0x00u8], MpDecodeKind::InvalidTag, 0usize);
}

/// 验证 u128 目标收到非 16 字节 bin 时报 `InvalidTag`。
/// Verify u128 reports `InvalidTag` for a bin payload that is not 16 bytes.
///
/// - 目标 / Goal：`0xc4 0x0f` + 15 字节，长度不是 16；错误定位在长度头结束处
///   （绝对偏移 2）。
///   / `0xc4 0x0f` plus 15 bytes has length 15; the error points at the end of
///   the length header (absolute offset 2).
/// - 手段 / Method：1 字节窗口同步解码。
///   / Decode through the 1-byte sync window.
/// - 判定 / Criteria：kind 为 `Token(InvalidTag)`，`sum() == 2`。
///   / The kind is `Token(InvalidTag)` and `sum() == 2`.
#[test]
fn error_u128_wrong_len_() {
    let mut bytes = vec![0xc4u8, 0x0fu8];
    bytes.extend_from_slice(&[0x00u8; 15usize]);
    assert_token_error_(TokenKind::U128, &bytes, MpDecodeKind::InvalidTag, 2usize);
}

/// 验证 u128 目标收到非 bin tag 时报 `InvalidTag`。
/// Verify u128 reports `InvalidTag` for a non-bin tag.
///
/// - 目标 / Goal：`0xcc` 是 uint8，不是 bin8/16/32；错误定位在 tag 本身（0）。
///   / `0xcc` is uint8, not bin8/16/32; the error points at the tag (0).
/// - 手段 / Method：1 字节窗口同步解码。
///   / Decode through the 1-byte sync window.
/// - 判定 / Criteria：kind 为 `Token(InvalidTag)`，`sum() == 0`。
///   / The kind is `Token(InvalidTag)` and `sum() == 0`.
#[test]
fn error_u128_invalid_tag_() {
    assert_token_error_(
        TokenKind::U128,
        &[0xccu8, 0x10u8],
        MpDecodeKind::InvalidTag,
        0usize,
    );
}

/// 验证 1 字节窗口下的截断输入报 `UnexpectedEof`。
/// Verify truncated input reports `UnexpectedEof` through the one-byte window.
///
/// - 目标 / Goal：u64 目标只收到 `0xcc`（缺 1 字节 payload）时，驱动按 token
///   层截断语义报 `Token(UnexpectedEof)`，偏移为已消费 1 字节。
///   / When a u64 target receives only `0xcc` (missing its payload byte), the
///   driver reports `Token(UnexpectedEof)` with 1 consumed byte.
/// - 手段 / Method：1 字节窗口同步解码。
///   / Decode through the 1-byte sync window.
/// - 判定 / Criteria：kind 为 `Token(UnexpectedEof)`，`read() == 0`、
///   `sum() == 1`。
///   / The kind is `Token(UnexpectedEof)`, `read() == 0` and `sum() == 1`.
#[test]
fn error_truncated_1byte_window_() {
    match decode_scalar_(TokenKind::U64, &[0xccu8]) {
        Err(DecodeFailure::Machine(error)) => {
            assert_eq!(
                error.kind(),
                MpMessageDecodeKind::Token(MpDecodeKind::UnexpectedEof)
            );
            assert_eq!(error.read(), 0usize);
            assert_eq!(error.sum(), 1usize);
        }
        other => panic!("期望 UnexpectedEof，实际 {other:?}"),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：Option 的两条路径对新 kind 生效
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `OptionRepr::Null` 下 leaf `Option<T>` 对所有新 kind 生效。
/// Verify `OptionRepr::Null` works for leaf `Option<T>` across new kinds.
///
/// - 目标 / Goal：`NeedValue{kind}` 位置的 `0xc0` 直接发
///   `Value { kind, value: Null }`，不进入叶子 codec；非 nil 值仍按 kind 解码。
///   / `0xc0` at a `NeedValue{kind}` position emits `Value { kind, Null }`
///   without entering the leaf codec; non-nil values still decode by kind.
/// - 手段 / Method：用 `with_option_repr(OptionRepr::Null)` 配置，先对若干新
///   kind 解码 `[0xc0]`，再解码一个正常 `i128` 值。
///   / Configure `with_option_repr(OptionRepr::Null)`, decode `[0xc0]` for
///   several new kinds, then decode a normal `i128` value.
/// - 判定 / Criteria：nil 输入得到 `Scalar::Null`；正常输入得到对应标量。
///   / nil yields `Scalar::Null`; the normal value yields its scalar.
#[test]
fn option_repr_null_new_kinds_() {
    let config = MpFormatConfig::map_tag_default().with_option_repr(OptionRepr::Null);
    for kind in [
        TokenKind::U8,
        TokenKind::U128,
        TokenKind::I8,
        TokenKind::I128,
        TokenKind::F32,
        TokenKind::F64,
        TokenKind::Bool,
        TokenKind::Char,
    ] {
        let decoded = decode_sync_generic_(LeafParser::new_(kind), &[0xc0u8], &config)
            .expect("OptionRepr::Null 的 nil 解码不应失败");
        assert_eq!(decoded, Scalar::Null, "{kind:?} 的 nil 应解出 Null");
    }
    let decoded = decode_sync_generic_(
        LeafParser::new_(TokenKind::I128),
        &i128_wire_(-2i128),
        &config,
    )
    .expect("OptionRepr::Null 下的正常值解码不应失败");
    assert_eq!(decoded, Scalar::I128(-2i128));
}

/// 验证 `NeedElemOrEnd { allow_null: true }` 对所有新 kind 生效。
/// Verify `NeedElemOrEnd { allow_null: true }` works for new kinds.
///
/// - 目标 / Goal：`Vec<Option<T>>` 元素位置的 `0xc0` 发
///   `Value { kind, Null }`，非 nil 元素按 kind 解码；wire 与编码一致。
///   / `0xc0` at a `Vec<Option<T>>` element emits `Value { kind, Null }` and
///   non-nil elements decode by kind; wire matches the encoding.
/// - 手段 / Method：用最小 SeqGen 编码 `[None, Some(v)]`，再断言字节并用
///   `allow_null = true` 的 SeqParser 解码；覆盖 u16 与 f64 两种元素。
///   / Encode `[None, Some(v)]` with the minimal SeqGen, assert bytes, then
///   decode with `allow_null = true`; cover u16 and f64 elements.
/// - 判定 / Criteria：字节含 `0xc0` 元素；解码结果等于 `[Null, Some(v)]`。
///   / The bytes contain a `0xc0` element; the decoded vector equals
///   `[Null, Some(v)]`.
#[test]
fn vec_option_elements_new_kinds_() {
    let config = MpFormatConfig::map_tag_default();

    let mut generator = SeqGen::new_(
        TokenKind::U16,
        vec![EncodeValue::Null, EncodeValue::U16(0x1234u16)],
    );
    let bytes = encode_sync_generic_(&mut generator, &config).expect("u16 元素编码不应失败");
    assert_eq!(bytes, vec![0x92u8, 0xc0u8, 0xcdu8, 0x12u8, 0x34u8]);
    let decoded = decode_sync_generic_(SeqParser::new_(TokenKind::U16, true), &bytes, &config)
        .expect("u16 元素解码不应失败");
    assert_eq!(decoded, vec![Scalar::Null, Scalar::U16(0x1234u16)]);

    let mut generator = SeqGen::new_(
        TokenKind::F64,
        vec![EncodeValue::Null, EncodeValue::F64(1.5f64)],
    );
    let bytes = encode_sync_generic_(&mut generator, &config).expect("f64 元素编码不应失败");
    assert_eq!(
        bytes,
        vec![
            0x92u8, 0xc0u8, 0xcbu8, 0x3fu8, 0xf8u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8
        ]
    );
    let decoded = decode_sync_generic_(SeqParser::new_(TokenKind::F64, true), &bytes, &config)
        .expect("f64 元素解码不应失败");
    assert_eq!(decoded.len(), 2usize);
    assert_eq!(decoded[0], Scalar::Null);
    assert!(scalar_eq_(&decoded[1], &Scalar::F64(1.5f64)));
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：真实异步与同步一致
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证代表性标量的真实异步编解码与同步完全一致。
/// Verify real async encode/decode matches sync for representative scalars.
///
/// - 目标 / Goal：同一产品机在 `abs_buff` 异步设备（1 字节 demand）下产出与
///   同步一致的字节与结果，覆盖多字节整数、浮点、char 与 unit。
///   / The same product machines produce identical bytes/results on `abs_buff`
///   devices with a 1-byte demand, covering multi-byte ints, floats, char, unit.
/// - 手段 / Method：先取同步字节，再用异步 generator 编码、用异步 parser 解码。
///   / Take sync bytes, then run async encode and async decode.
/// - 判定 / Criteria：异步编码字节 == 同步字节；异步解码结果 == 同步结果。
///   / Async bytes equal sync bytes; async decode equals sync decode.
#[test]
fn async_matches_sync_representative_() {
    let cases: Vec<(TokenKind, EncodeValue<'static>, Scalar)> = vec![
        (TokenKind::U8, EncodeValue::U8(200u8), Scalar::U8(200u8)),
        (
            TokenKind::U64,
            EncodeValue::U64(u64::MAX),
            Scalar::U64(u64::MAX),
        ),
        (
            TokenKind::I64,
            EncodeValue::I64(i64::MIN),
            Scalar::I64(i64::MIN),
        ),
        (
            TokenKind::U128,
            EncodeValue::U128(u128::MAX),
            Scalar::U128(u128::MAX),
        ),
        (
            TokenKind::I128,
            EncodeValue::I128(i128::MIN),
            Scalar::I128(i128::MIN),
        ),
        (
            TokenKind::F32,
            EncodeValue::F32(1.5f32),
            Scalar::F32(1.5f32),
        ),
        (
            TokenKind::F64,
            EncodeValue::F64(f64::MAX),
            Scalar::F64(f64::MAX),
        ),
        (TokenKind::Bool, EncodeValue::Bool(true), Scalar::Bool(true)),
        (TokenKind::Char, EncodeValue::Char('中'), Scalar::Char('中')),
        (TokenKind::Unit, EncodeValue::Null, Scalar::Unit),
    ];
    for (kind, value, expected) in cases {
        let sync_bytes = encode_scalar_(kind, value.clone()).expect("同步编码不应失败");
        let async_bytes = encode_async_scalar_(kind, value).expect("异步编码不应失败");
        assert_eq!(async_bytes, sync_bytes, "{kind:?} 异步编码字节与同步不一致");
        let sync_decoded = decode_scalar_(kind, &sync_bytes).expect("同步解码不应失败");
        let async_decoded = decode_async_scalar_(kind, &sync_bytes).expect("异步解码不应失败");
        assert!(
            scalar_eq_(&async_decoded, &sync_decoded),
            "{kind:?} 异步解码与同步不一致"
        );
        assert!(
            scalar_eq_(&async_decoded, &expected),
            "{kind:?} 异步解码结果不符"
        );
    }
}
