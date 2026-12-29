//! v0.3 small-scale probe.
//!
//! 目标：验证“目标类型参数化的 codec trait + 可组合静态子机”是否仍能在
//! 不引入 dyn / 不破坏 sans-io 协议的前提下工作。

#![allow(dead_code, unused_imports, clippy::all)]

use core::alloc::{AllocError, Allocator, Layout};
use core::marker::PhantomData;
use core::ptr::NonNull;
use std::alloc::Global;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};
use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};
use abs_denco::message::{
    AllocProvider, DecodeAction, DecodeCtx, ElemKind, EncodeAck, EncodeAction, MessageConfig,
    TagWidth, TokenEvent, TokenKind, TokenKindMask, TrDecodeCtx, TrEncodeCtx,
    TrMessageDecoder, TrMessageEncoder, TrMessageError, ValueRef,
};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};

mod v03 {
    use super::*;

    /// 目标类型参数化的编码 trait（v0.3 原型）。
    pub trait TrEncode<T: ?Sized = Self> {
        fn encoder_with_ctx<'v, C>(
            value: &'v T,
            ctx: C,
        ) -> impl TrMessageEncoder<'v, Value = T>
        where
            C: TrEncodeCtx,
            T: 'v;
    }

    /// 目标类型参数化的解码 trait（v0.3 原型）。
    pub trait TrDecode<T = Self> {
        type Alloc: Allocator;

        fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = T>
        where
            C: TrDecodeCtx<Alloc = Self::Alloc> + Clone;
    }
}

use v03::{TrDecode, TrEncode};

// ============================================================================
// 叶子适配器：Port 在 wire 上是 U32，但目标类型是 Port(u16)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Port(u16);

struct PortAsU32;

struct PortDecoder {
    got_: Option<Port>,
}

impl TrMessageDecoder for PortDecoder {
    type Output = Port;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U32,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::U32,
                value: ValueRef::U32(value),
            } => {
                let narrowed =
                    u16::try_from(value).map_err(|_| TrMessageError::WrongType)?;
                self.got_ = Some(Port(narrowed));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

impl TrDecode<Port> for PortAsU32 {
    type Alloc = Global;

    fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = Port>
    where
        C: TrDecodeCtx<Alloc = Global> + Clone,
    {
        PortDecoder { got_: None }
    }
}

struct PortEncoder {
    value_: Port,
    done_: bool,
}

impl<'v> TrMessageEncoder<'v> for PortEncoder {
    type Value = Port;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.done_ {
            EncodeAction::Done
        } else {
            EncodeAction::WriteValue {
                kind: TokenKind::U32,
                value: ValueRef::U32(u32::from(self.value_.0)),
            }
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if ack == EncodeAck::Value {
            self.done_ = true;
        }
    }
}

impl TrEncode<Port> for PortAsU32 {
    fn encoder_with_ctx<'v, C>(
        value: &'v Port,
        _ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = Port>
    where
        C: TrEncodeCtx,
        Port: 'v,
    {
        PortEncoder {
            value_: *value,
            done_: false,
        }
    }
}

// ============================================================================
// 通用序列适配器：Seq<A> 把 Vec<T> 适配为“逐元素使用 A”
// ============================================================================

struct Seq<A>(PhantomData<A>);

#[derive(Clone)]
struct TestAlloc;

impl Default for TestAlloc {
    fn default() -> Self {
        TestAlloc
    }
}

unsafe impl Allocator for TestAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        Global.allocate(layout)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        unsafe { Global.deallocate(ptr, layout) }
    }
}

struct SeqDecoder<T, AOuter: Allocator, D, F> {
    factory_: F,
    alloc_: Option<AOuter>,
    child_: Option<D>,
    child_started_: bool,
    buffer_: Option<Vec<T, AOuter>>,
    done_: Option<Vec<T, AOuter>>,
}

impl<T, AOuter, D, F> SeqDecoder<T, AOuter, D, F>
where
    AOuter: Allocator,
    D: TrMessageDecoder<Output = T>,
    F: Fn() -> D,
{
    fn new_(factory_: F, alloc_: AOuter) -> Self {
        Self {
            factory_,
            alloc_: Some(alloc_),
            child_: None,
            child_started_: false,
            buffer_: None,
            done_: None,
        }
    }

    fn begin_next_(&mut self) -> Result<DecodeAction, TrMessageError> {
        let child = (self.factory_)();
        let action = child.start();
        self.child_ = Some(child);
        self.child_started_ = false;
        match action {
            DecodeAction::NeedStructBegin { .. }
            | DecodeAction::NeedSeqBegin
            | DecodeAction::NeedMapBegin
            | DecodeAction::NeedEnumHead => match action.elem_kind() {
                Some(elem) => Ok(DecodeAction::NeedElemOrEnd {
                    elem,
                    allow_null: false,
                }),
                None => Err(TrMessageError::UnexpectedToken),
            },
            DecodeAction::NeedValue { kind } => Ok(DecodeAction::NeedElemOrEnd {
                elem: ElemKind::Value(kind),
                allow_null: false,
            }),
            DecodeAction::NeedValueOneOf { kinds } => Ok(DecodeAction::NeedElemOrEnd {
                elem: ElemKind::ValueOneOf(kinds),
                allow_null: false,
            }),
            other => Ok(other),
        }
    }
}

impl<T, AOuter, D, F> TrMessageDecoder for SeqDecoder<T, AOuter, D, F>
where
    AOuter: Allocator,
    D: TrMessageDecoder<Output = T>,
    F: Fn() -> D,
{
    type Output = Vec<T, AOuter>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.done_.is_some() {
            return Err(TrMessageError::UnexpectedToken);
        }
        if self.buffer_.is_none() {
            let TokenEvent::SeqBegin { .. } = event else {
                return Err(TrMessageError::UnexpectedToken);
            };
            let alloc = self.alloc_.take().ok_or(TrMessageError::UnexpectedToken)?;
            self.buffer_ = Some(Vec::new_in(alloc));
            return self.begin_next_();
        }
        if !self.child_started_ {
            if matches!(event, TokenEvent::SeqEnd) {
                self.child_ = None;
                let buffer = self
                    .buffer_
                    .take()
                    .ok_or(TrMessageError::UnexpectedToken)?;
                self.done_ = Some(buffer);
                return Ok(DecodeAction::Done);
            }
        }
        let action = match self.child_.as_mut() {
            Some(child) => child.on_event(event)?,
            None => return Err(TrMessageError::UnexpectedToken),
        };
        self.child_started_ = true;
        if !matches!(action, DecodeAction::Done) {
            return Ok(action);
        }
        let child = self
            .child_
            .take()
            .ok_or(TrMessageError::UnexpectedToken)?;
        let output = match child.finish() {
            Ok(value) => value,
            Err(_) => return Err(TrMessageError::UnexpectedToken),
        };
        self.buffer_
            .as_mut()
            .ok_or(TrMessageError::UnexpectedToken)?
            .push(output);
        self.begin_next_()
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.done_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

impl<A, T, AOuter> TrDecode<Vec<T, AOuter>> for Seq<A>
where
    A: TrDecode<T, Alloc = Global>,
    AOuter: Allocator,
{
    type Alloc = AOuter;

    fn decoder_with_ctx<C>(
        ctx: C,
    ) -> impl TrMessageDecoder<Output = Vec<T, AOuter>>
    where
        C: TrDecodeCtx<Alloc = AOuter> + Clone,
    {
        let config = ctx.message_config();
        let alloc = ctx.provider().alloc();
        let factory = move || {
            <A as TrDecode<T>>::decoder_with_ctx(
                DecodeCtx::<Global, _>::default_alloc(config),
            )
        };
        SeqDecoder::<T, AOuter, _, _>::new_(factory, alloc)
    }
}

/// 子适配器需要与输出容器相同的 allocator A 时的组合器。
struct SeqIn<A>(PhantomData<A>);

impl<A, T, AOuter> TrDecode<Vec<T, AOuter>> for SeqIn<A>
where
    A: TrDecode<T, Alloc = AOuter>,
    AOuter: Allocator,
{
    type Alloc = AOuter;

    fn decoder_with_ctx<C>(
        ctx: C,
    ) -> impl TrMessageDecoder<Output = Vec<T, AOuter>>
    where
        C: TrDecodeCtx<Alloc = AOuter> + Clone,
    {
        let alloc = ctx.provider().alloc();
        let factory = move || <A as TrDecode<T>>::decoder_with_ctx(ctx.clone());
        SeqDecoder::<T, AOuter, _, _>::new_(factory, alloc)
    }
}

enum SeqEncoderState<D> {
    Start,
    Next,
    Child(D),
    End,
}

struct SeqEncoder<'v, T, AOuter, D, F>
where
    T: 'v,
    AOuter: Allocator,
{
    data_: &'v Vec<T, AOuter>,
    config_: MessageConfig,
    factory_: F,
    state_: SeqEncoderState<D>,
    offset_: usize,
    done_: bool,
}

impl<'v, T, AOuter, D, F> SeqEncoder<'v, T, AOuter, D, F>
where
    AOuter: Allocator,
{
    fn new_(data_: &'v Vec<T, AOuter>, config_: MessageConfig, factory_: F) -> Self {
        Self {
            data_,
            config_,
            factory_,
            state_: SeqEncoderState::Start,
            offset_: 0usize,
            done_: false,
        }
    }
}

impl<'v, T, AOuter, D, F> TrMessageEncoder<'v>
    for SeqEncoder<'v, T, AOuter, D, F>
where
    T: 'v,
    AOuter: Allocator,
    F: Fn(&'v T, MessageConfig) -> D,
    D: TrMessageEncoder<'v, Value = T>,
{
    type Value = Vec<T, AOuter>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        loop {
            match &mut self.state_ {
                SeqEncoderState::Start => {
                    self.state_ = SeqEncoderState::Next;
                    return EncodeAction::WriteSeqBegin {
                        count: self.data_.len(),
                    };
                }
                SeqEncoderState::Next => {
                    if self.offset_ >= self.data_.len() {
                        self.state_ = SeqEncoderState::End;
                        return EncodeAction::WriteSeqEnd;
                    }
                    let child = (self.factory_)(&self.data_[self.offset_], self.config_);
                    self.state_ = SeqEncoderState::Child(child);
                }
                SeqEncoderState::Child(_) => {
                    let action = match &mut self.state_ {
                        SeqEncoderState::Child(child) => child.next(),
                        _ => unreachable!(),
                    };
                    if !matches!(action, EncodeAction::Done) {
                        return action;
                    }
                    self.offset_ += 1usize;
                    self.state_ = SeqEncoderState::Next;
                }
                SeqEncoderState::End => {
                    if self.done_ {
                        return EncodeAction::Done;
                    }
                    return EncodeAction::Done;
                }
            }
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match &mut self.state_ {
            SeqEncoderState::Child(child) => child.ack(ack),
            SeqEncoderState::End => {
                if ack == EncodeAck::SeqEnd {
                    self.done_ = true;
                }
            }
            _ => {}
        }
    }
}

impl<A, T, AOuter> TrEncode<Vec<T, AOuter>> for Seq<A>
where
    A: TrEncode<T>,
    AOuter: Allocator,
{
    fn encoder_with_ctx<'v, C>(
        value: &'v Vec<T, AOuter>,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = Vec<T, AOuter>>
    where
        C: TrEncodeCtx,
        Vec<T, AOuter>: 'v,
    {
        let config = ctx.message_config();
        let factory = |element: &'v T, cfg: MessageConfig| {
            <A as TrEncode<T>>::encoder_with_ctx(element, cfg)
        };
        SeqEncoder::new_(value, config, factory)
    }
}

// ============================================================================
// 自目标默认参数验证：旧 trait 的桥接实现也能作为“默认 T = Self”
// ============================================================================

impl TrDecode for u16 {
    type Alloc = Global;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = u16>
    where
        C: TrDecodeCtx<Alloc = Global> + Clone,
    {
        <u16 as abs_denco::message::TrDecode>::decoder_with_ctx(ctx)
    }
}

impl TrEncode for u16 {
    fn encoder_with_ctx<'v, C>(
        value: &'v u16,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = u16>
    where
        C: TrEncodeCtx,
        u16: 'v,
    {
        <u16 as abs_denco::message::TrEncode>::encoder_with_ctx(value, ctx)
    }
}

fn assert_self_codec<T: TrEncode + TrDecode<Alloc = Global>>() {}

// ============================================================================
// 驱动现有 JSON wrapper（证明格式 wrapper 无需感知适配器）
// ============================================================================

fn encode_1byte_<T, E>(mut encoder: E) -> Vec<u8>
where
    E: TrEncoder<T>,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut tx = [0u8; 1usize];
        match machine.feed(&mut tx).expect("编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return out;
            }
        }
    }
}

fn decode_1byte_<T, D>(mut decoder: D, bytes: &[u8]) -> Result<T, D::Error>
where
    D: TrDecoder<T, Output = T>,
    D::Error: core::fmt::Debug,
{
    let mut pos = 0usize;
    {
        let mut machine = decoder.machine();
        loop {
            let end = (pos + 1usize).min(bytes.len());
            match machine.feed(&bytes[pos..end])? {
                DecodeMachineStatus::Progress { read, .. } => {
                    if read == 0usize && end < bytes.len() {
                        panic!("输入未耗尽时解码必须前进");
                    }
                    pos += read;
                    if pos == bytes.len() && read == 0usize {
                        panic!("输入耗尽但解码未完成");
                    }
                }
                DecodeMachineStatus::Success { .. } => break,
            }
        }
    }
    decoder
        .try_into_output()
        .map_err(|_| panic!("Success 后必须能取走输出"))
}

// ============================================================================
// 记录值 → 静态子机重放：回溯/重试适配器的基础探针
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
enum RecVal {
    U32(u32),
    Seq(Vec<RecVal>),
}

struct RecFrame<'a> {
    elems_: &'a [RecVal],
    next_: usize,
}

fn take_current_<'a>(
    root_used_: &mut bool,
    frames_: &mut Vec<RecFrame<'a>>,
    root_: &'a RecVal,
) -> Option<&'a RecVal> {
    if let Some(frame_) = frames_.last_mut()
        && frame_.next_ < frame_.elems_.len()
    {
        let node_ = &frame_.elems_[frame_.next_];
        frame_.next_ += 1;
        return Some(node_);
    }
    if !*root_used_ {
        *root_used_ = true;
        return Some(root_);
    }
    None
}

/// 把记录的语义值按静态子机的 `DecodeAction` 重放给它。
///
/// 子机本身没有变化；它只看到原本的 `TokenEvent`。
fn replay_decode_<T, D>(mut decoder_: D, root_: &RecVal) -> Result<T, String>
where
    D: TrMessageDecoder<Output = T>,
{
    let mut frames_: Vec<RecFrame<'_>> = Vec::new();
    let mut root_used_ = false;
    let mut action_ = decoder_.start();
    loop {
        match action_ {
            DecodeAction::Done => {
                return decoder_
                    .finish()
                    .map_err(|_| "finish 未处于 Done 状态".to_string());
            }
            DecodeAction::NeedValue {
                kind: TokenKind::U32,
            } => {
                let Some(node_) =
                    take_current_(&mut root_used_, &mut frames_, root_)
                else {
                    return Err("记录值已耗尽".to_string());
                };
                let RecVal::U32(value_) = node_ else {
                    return Err("记录值与 NeedValue(U32) 不符".to_string());
                };
                action_ = decoder_
                    .on_event(TokenEvent::Value {
                        kind: TokenKind::U32,
                        value: ValueRef::U32(*value_),
                    })
                    .map_err(|error_| format!("{error_:?}"))?;
            }
            DecodeAction::NeedSeqBegin => {
                let Some(node_) =
                    take_current_(&mut root_used_, &mut frames_, root_)
                else {
                    return Err("记录值已耗尽".to_string());
                };
                let RecVal::Seq(elems_) = node_ else {
                    return Err("记录值与 NeedSeqBegin 不符".to_string());
                };
                frames_.push(RecFrame {
                    elems_,
                    next_: 0,
                });
                action_ = decoder_
                    .on_event(TokenEvent::SeqBegin { count: None })
                    .map_err(|error_| format!("{error_:?}"))?;
            }
            DecodeAction::NeedElemOrEnd { elem, .. } => {
                let next_ = {
                    let frame_ = frames_
                        .last_mut()
                        .ok_or_else(|| "元素请求发生在序列之外".to_string())?;
                    if frame_.next_ < frame_.elems_.len() {
                        let node_ = &frame_.elems_[frame_.next_];
                        frame_.next_ += 1;
                        Some(node_)
                    } else {
                        None
                    }
                };
                match next_ {
                    None => {
                        frames_.pop();
                        action_ = decoder_
                            .on_event(TokenEvent::SeqEnd)
                            .map_err(|error_| format!("{error_:?}"))?;
                    }
                    Some(node_) => match (elem, node_) {
                        (
                            ElemKind::Value(TokenKind::U32),
                            RecVal::U32(value_),
                        ) => {
                            action_ = decoder_
                                .on_event(TokenEvent::Value {
                                    kind: TokenKind::U32,
                                    value: ValueRef::U32(*value_),
                                })
                                .map_err(|error_| format!("{error_:?}"))?;
                        }
                        (ElemKind::Seq, RecVal::Seq(elems_)) => {
                            frames_.push(RecFrame {
                                elems_,
                                next_: 0,
                            });
                            action_ = decoder_
                                .on_event(TokenEvent::SeqBegin {
                                    count: None,
                                })
                                .map_err(|error_| format!("{error_:?}"))?;
                        }
                        _ => {
                            return Err(format!(
                                "记录节点与元素请求不符：{elem:?} / {node_:?}"
                            ));
                        }
                    },
                }
            }
            other => {
                return Err(format!("回放探针暂不支持动作 {other:?}"));
            }
        }
    }
}

struct WrongKindDecoder;

impl TrMessageDecoder for WrongKindDecoder {
    type Output = Port;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U32,
        }
    }

    fn on_event(
        &mut self,
        _event: TokenEvent<'_>,
    ) -> Result<DecodeAction, TrMessageError> {
        Err(TrMessageError::WrongType)
    }

    fn finish(self) -> Result<Self::Output, Self> {
        Err(self)
    }
}

fn main() {
    assert_self_codec::<u16>();

    let config = JsonFormatConfig::compact_default();

    // 叶子适配器 + 目标类型参数化 trait + 现有 JSON wrapper。
    let value = Port(7u16);
    let generator = <PortAsU32 as TrEncode<Port>>::encoder_with_ctx(
        &value,
        config.message,
    );
    let encoded = encode_1byte_::<Port, _>(JsonEncoder::new(generator, config));
    assert_eq!(encoded, b"7");

    let ctx = DecodeCtx::<Global, _>::default_alloc(config.message);
    let decoder = JsonDecoder::new(
        <PortAsU32 as TrDecode<Port>>::decoder_with_ctx(ctx),
        config,
    );
    let decoded: Port = decode_1byte_::<Port, _>(decoder, b"7 ").unwrap();
    assert_eq!(decoded, value);

    // 通用容器适配器的静态组合（单层与两层）。
    let values = vec![Port(1), Port(2), Port(3)];
    let generator = <Seq<PortAsU32> as TrEncode<Vec<Port>>>::encoder_with_ctx(
        &values,
        config.message,
    );
    let encoded =
        encode_1byte_::<Vec<Port>, _>(JsonEncoder::new(generator, config));
    assert_eq!(encoded, b"[1,2,3]");

    let ctx = DecodeCtx::<Global, _>::default_alloc(config.message);
    let decoder = JsonDecoder::new(
        <Seq<PortAsU32> as TrDecode<Vec<Port>>>::decoder_with_ctx(ctx),
        config,
    );
    let decoded: Vec<Port> =
        decode_1byte_::<Vec<Port>, _>(decoder, b"[1,2,3]").unwrap();
    assert_eq!(decoded, values);

    let nested_values = vec![vec![Port(1), Port(2)], vec![Port(3)]];
    let generator =
        <Seq<Seq<PortAsU32>> as TrEncode<Vec<Vec<Port>>>>::encoder_with_ctx(
            &nested_values,
            config.message,
        );
    let encoded = encode_1byte_::<Vec<Vec<Port>>, _>(JsonEncoder::new(
        generator, config,
    ));
    assert_eq!(encoded, b"[[1,2],[3]]");

    let ctx = DecodeCtx::<Global, _>::default_alloc(config.message);
    let decoder = JsonDecoder::new(
        <Seq<Seq<PortAsU32>> as TrDecode<Vec<Vec<Port>>>>::decoder_with_ctx(ctx),
        config,
    );
    let decoded = decode_1byte_::<Vec<Vec<Port>>, _>(
        decoder,
        b"[[1,2],[3]]",
    )
    .unwrap();
    assert_eq!(decoded, nested_values);

    // 自定义 allocation：输出容器使用 TestAlloc，叶子适配器用 Global 子 ctx。
    let custom_values: Vec<Vec<Port>, TestAlloc> = {
        let mut outer = Vec::new_in(TestAlloc);
        outer.push(vec![Port(1), Port(2)]);
        outer.push(vec![Port(3)]);
        outer
    };
    let generator =
        <Seq<Seq<PortAsU32>> as TrEncode<Vec<Vec<Port>, TestAlloc>>>::encoder_with_ctx(
            &custom_values,
            config.message,
        );
    let encoded =
        encode_1byte_::<Vec<Vec<Port>, TestAlloc>, _>(JsonEncoder::new(
            generator, config,
        ));
    assert_eq!(encoded, b"[[1,2],[3]]");

    let ctx = DecodeCtx::<TestAlloc, _>::default_alloc(config.message);
    let decoder = JsonDecoder::new(
        <Seq<Seq<PortAsU32>> as TrDecode<Vec<Vec<Port>, TestAlloc>>>::decoder_with_ctx(
            ctx,
        ),
        config,
    );
    let decoded = decode_1byte_::<Vec<Vec<Port>, TestAlloc>, _>(
        decoder,
        b"[[1,2],[3]]",
    )
    .unwrap();
    assert_eq!(decoded.as_slice()[0].as_slice(), &[Port(1), Port(2)]);
    assert_eq!(decoded.as_slice()[1].as_slice(), &[Port(3)]);

    // 子适配器与输出容器同用 TestAlloc：SeqIn 组合器。
    let same_values: Vec<Vec<Port, TestAlloc>, TestAlloc> = {
        let mut outer = Vec::new_in(TestAlloc);
        let mut inner = Vec::new_in(TestAlloc);
        inner.push(Port(1));
        inner.push(Port(2));
        outer.push(inner);
        let mut inner = Vec::new_in(TestAlloc);
        inner.push(Port(3));
        outer.push(inner);
        outer
    };
    let generator = <Seq<Seq<PortAsU32>> as TrEncode<
        Vec<Vec<Port, TestAlloc>, TestAlloc>,
    >>::encoder_with_ctx(&same_values, config.message);
    let encoded =
        encode_1byte_::<Vec<Vec<Port, TestAlloc>, TestAlloc>, _>(
            JsonEncoder::new(generator, config),
        );
    assert_eq!(encoded, b"[[1,2],[3]]");

    let ctx = DecodeCtx::<TestAlloc, _>::default_alloc(config.message);
    let decoder = JsonDecoder::new(
        <SeqIn<Seq<PortAsU32>> as TrDecode<
            Vec<Vec<Port, TestAlloc>, TestAlloc>,
        >>::decoder_with_ctx(ctx),
        config,
    );
    let decoded = decode_1byte_::<Vec<Vec<Port, TestAlloc>, TestAlloc>, _>(
        decoder,
        b"[[1,2],[3]]",
    )
    .unwrap();
    assert_eq!(decoded.as_slice()[0].as_slice(), &[Port(1), Port(2)]);
    assert_eq!(decoded.as_slice()[1].as_slice(), &[Port(3)]);

    // 从同一份记录值重放到新的静态子机：回溯/重试适配器不需要修改子机。
    let recorded_ = RecVal::Seq(vec![
        RecVal::Seq(vec![RecVal::U32(1), RecVal::U32(2)]),
        RecVal::Seq(vec![RecVal::U32(3)]),
    ]);
    let ctx = DecodeCtx::<TestAlloc, _>::default_alloc(config.message);
    let replayed = replay_decode_::<
        Vec<Vec<Port>, TestAlloc>,
        _,
    >(
        <Seq<Seq<PortAsU32>> as TrDecode<
            Vec<Vec<Port>, TestAlloc>,
        >>::decoder_with_ctx(ctx),
        &recorded_,
    )
    .unwrap();
    assert_eq!(replayed.as_slice()[0].as_slice(), &[Port(1), Port(2)]);
    assert_eq!(replayed.as_slice()[1].as_slice(), &[Port(3)]);

    // 同一记录值先给失败机器，再给成功机器：重放状态彼此独立。
    let one_ = RecVal::U32(7);
    assert!(replay_decode_::<Port, _>(WrongKindDecoder, &one_).is_err());
    let ok_ = replay_decode_::<Port, _>(
        PortDecoder { got_: None },
        &one_,
    )
    .unwrap();
    assert_eq!(ok_, Port(7));

    println!("probe: all assertions passed");
}
