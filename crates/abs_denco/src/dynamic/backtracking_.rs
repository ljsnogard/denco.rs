//! 基于 `Recording` + 重放的回溯 / 重试适配器。
//!
//! 这些适配器在 `dynamic` feature 下可用，要求格式支持动态动作
//! （[`DecodeAny`](super::DecodeAny)）：
//!
//! - [`PickFirst`]：先记录一个任意值，再依次重放给 2..=4 个候选适配器；首个成功
//!   者返回，全失败返回首个错误并把其余错误放入 `ErrorAttachment::alternatives`；
//! - [`OneOrMany`]：`Seq` 记录走集合解码，其余形状重放给元素适配器后包成单元素；
//!   编码按 [`PreferOne`] / [`PreferMany`] 选择；
//! - [`DefaultOnError`]：记录并尝试内层适配器，失败时回退到内层的
//!   `initial_value`，再不行用 `T::default()`；
//! - [`VecSkipError`]：序列逐元素捕获并重放，失败元素跳过。
//!
//! # 缓冲预算
//!
//! 捕获遵循 `ctx.dynamic_budget().max_buffer_bytes`；超限返回
//! `TrMessageError::limit_exceeded("buffer")` 并直接传播（不视为候选失败）。
//!
//! # allocator 边界
//!
//! - `PickFirst` 的 `TrDecode::Alloc = Global`：它从任意父上下文投影出 `Global`
//!   子上下文（保留配置与预算），因此候选适配器需实现
//!   `AdapterDecode<Global, T>`；目标值若携带自定义 allocator，需先能在 `Global`
//!   上解码（例如字段类型用默认 `Global` 的 `Vec<T>`）；`OneOrMany` /
//!   `VecSkipError` 以目标 `Vec<T, AOuter>` 的 `AOuter` 为 `Alloc`，与容器适配器
//!   一致；`DefaultOnError` 的 `Alloc = A::Alloc` 并转发内层的 `AdapterDecode`。
//! - 回溯只发生在记录值上：候选子机每次都是新建的，要求 codec 构造无副作用。

use alloc::vec::Vec;
use core::{alloc::Allocator, marker::PhantomData};

use super::{
    decode_::CaptureDecoder_,
    recording_::{Recording, SourceSpan},
    replay_::{replay_into, replay_node_, replay_node_ref_},
    tree_::NodeRef_,
};
use crate::{
    allocator::Global,
    message::{
        AdapterDecode, AllocProvider, DecodeAction, DecodeCtx, DefaultProvider, EncodeAck,
        EncodeAction, MessageConfig, TagWidth, TokenEvent, TrDecode, TrDecodeCtx, TrEncode,
        TrEncodeCtx, TrMessageDecoder, TrMessageEncoder, TrMessageError,
    },
};

/// 构造一个保留父配置与动态预算的 `Global` 子上下文。
fn global_ctx_from_<C: TrDecodeCtx>(parent: &C) -> DecodeCtx<Global, DefaultProvider> {
    DecodeCtx::<Global, DefaultProvider>::default_alloc(parent.message_config())
        .with_dynamic_budget(parent.dynamic_budget())
}

/// 聚合候选错误：保留首个错误的附件（路径/偏移），把其余错误放入 `alternatives`。
fn aggregate_errors_(errors: Vec<TrMessageError>) -> TrMessageError {
    let mut iter = errors.into_iter();
    let Some(first) = iter.next() else {
        return TrMessageError::UnexpectedToken;
    };
    let alternatives: Vec<TrMessageError> = iter.collect();
    if alternatives.is_empty() {
        return first;
    }
    let attachment = first
        .attachment()
        .cloned()
        .unwrap_or_default()
        .with_alternatives(alternatives);
    first.with_attachment(attachment)
}

/// 用一个候选适配器（经 `AdapterDecode<Global, T>` 投影子上下文）重放记录。
fn try_candidate_<T, A, C>(ctx: &C, recording: &Recording<Global>) -> Result<T, TrMessageError>
where
    A: AdapterDecode<Global, T>,
    C: TrDecodeCtx<Alloc = Global>,
{
    let child_ctx = <A as AdapterDecode<Global, T>>::decode_ctx(ctx);
    let decoder = <A as TrDecode<T>>::decoder_with_ctx(child_ctx);
    replay_into(decoder, recording)
}

/// 候选元组（2..=4）在 `Global` 上下文上的重试与初值策略。
trait PickCandidates_<T, C: TrDecodeCtx<Alloc = Global>> {
    /// 依次尝试每个候选，返回首个成功或聚合错误。
    fn try_all_(ctx: &C, recording: &Recording<Global>) -> Result<T, TrMessageError>;

    /// 首个候选的 `initial_value`。
    fn initial_(ctx: &C) -> Option<T>;
}

macro_rules! impl_pick_candidates_ {
    (($($all:ident),+), $first:ident) => {
        impl<$($all,)+ T, C> PickCandidates_<T, C> for ($($all,)+)
        where
            $($all: AdapterDecode<Global, T>,)+
            C: TrDecodeCtx<Alloc = Global>,
        {
            fn try_all_(
                ctx: &C,
                recording: &Recording<Global>,
            ) -> Result<T, TrMessageError> {
                let mut errors: Vec<TrMessageError> = Vec::new();
                $(
                    match try_candidate_::<T, $all, C>(ctx, recording) {
                        Ok(value) => return Ok(value),
                        Err(error) => errors.push(error),
                    }
                )+
                Err(aggregate_errors_(errors))
            }

            fn initial_(ctx: &C) -> Option<T> {
                let child_ctx = <$first as AdapterDecode<Global, T>>::decode_ctx(ctx);
                <$first as TrDecode<T>>::initial_value(&child_ctx)
            }
        }
    };
}

impl_pick_candidates_!((A1, A2), A1);
impl_pick_candidates_!((A1, A2, A3), A1);
impl_pick_candidates_!((A1, A2, A3, A4), A1);

/// `PickFirst` 的捕获解码器：先录一个值，再交给候选元组重放。
struct PickFirstDecoder_<T, C, P>
where
    C: TrDecodeCtx<Alloc = Global>,
    P: PickCandidates_<T, C>,
{
    ctx_: C,
    capture_: CaptureDecoder_<Global, C::Provider>,
    output_: Option<T>,
    marker_: PhantomData<fn() -> P>,
}

impl<T, C, P> PickFirstDecoder_<T, C, P>
where
    C: TrDecodeCtx<Alloc = Global>,
    P: PickCandidates_<T, C>,
{
    fn new_(ctx: C) -> Self {
        let capture_ = CaptureDecoder_::new_(ctx.provider(), ctx.dynamic_budget());
        PickFirstDecoder_ {
            ctx_: ctx,
            capture_,
            output_: None,
            marker_: PhantomData,
        }
    }
}

impl<T, C, P> TrMessageDecoder for PickFirstDecoder_<T, C, P>
where
    C: TrDecodeCtx<Alloc = Global>,
    P: PickCandidates_<T, C>,
{
    type Output = T;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        self.capture_.start_action_()
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        let action = self.capture_.feed_(event)?;
        if action != DecodeAction::Done {
            return Ok(action);
        }
        let Some(recording) = self.capture_.take_recording_() else {
            return Err(TrMessageError::UnexpectedToken);
        };
        let value = P::try_all_(&self.ctx_, &recording)?;
        self.output_ = Some(value);
        Ok(DecodeAction::Done)
    }

    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

macro_rules! impl_pick_first_ {
    (($($all:ident),+), $first:ident) => {
        impl<$($all,)+ T> TrDecode<T> for PickFirst<($($all,)+)>
        where
            $($all: AdapterDecode<Global, T>,)+
        {
            type Alloc = Global;

            fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = T>
            where
                C: TrDecodeCtx<Alloc = Self::Alloc>,
            {
                PickFirstDecoder_::<T, C, ($($all,)+)>::new_(ctx)
            }

            fn initial_value<C>(ctx: &C) -> Option<T>
            where
                C: TrDecodeCtx<Alloc = Self::Alloc>,
            {
                <($($all,)+) as PickCandidates_<T, C>>::initial_(ctx)
            }
        }

        impl<$($all,)+ T> TrEncode<T> for PickFirst<($($all,)+)>
        where
            $first: TrEncode<T>,
        {
            fn encoder_with_ctx<'v, C>(
                value: &'v T,
                ctx: C,
            ) -> impl TrMessageEncoder<'v, Value = T>
            where
                C: TrEncodeCtx,
                T: 'v,
            {
                <$first as TrEncode<T>>::encoder_with_ctx(value, ctx)
            }
        }

        impl<Outer: Allocator, $($all,)+ T> AdapterDecode<Outer, T>
            for PickFirst<($($all,)+)>
        where
            $($all: AdapterDecode<Global, T>,)+
        {
            type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

            fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
                global_ctx_from_(parent)
            }
        }
    };
}

impl_pick_first_!((A1, A2), A1);
impl_pick_first_!((A1, A2, A3), A1);
impl_pick_first_!((A1, A2, A3, A4), A1);

/// 依次尝试多个候选适配器的回溯适配器（2..=4 元组）。
///
/// 解码时先经 `NeedAny` 捕获一个 `Recording`（遵循 `DynamicBudget`），再为每个
/// 候选构造全新子机按顺序重放；首个成功者返回。全部失败时返回首个候选错误，并把
/// 其余候选错误放入其 [`crate::message::ErrorAttachment::alternatives`]（保留首个错误的路径/偏移）。
///
/// `initial_value` 与编码均使用第一个候选。`Alloc = Global`：候选需实现
/// `AdapterDecode<Global, T>`。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{replay_into, PickFirst, Recording, Value};
/// use abs_denco::message::{
///     adapters::Same, DecodeCtx, DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy,
///     TrDecode, UnknownPolicy,
/// };
/// use std::alloc::Global;
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let recording = Recording::from_value(&Value::<Global>::U64(7));
/// let decoder = <PickFirst<(Same, Same)> as TrDecode<u32>>::decoder_with_ctx(
///     DecodeCtx::value(config, Global),
/// );
/// let value: u32 = replay_into(decoder, &recording).expect("第一个候选应成功解码 U64(7) -> u32");
/// assert_eq!(value, 7u32);
/// ```
pub struct PickFirst<T> {
    marker_: PhantomData<fn() -> T>,
}

/// 标记：`OneOrMany` 编码时若恰好 1 个元素则使用单值形式（默认）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreferOne;

/// 标记：`OneOrMany` 编码时总是使用序列形式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreferMany;

/// 单值或序列的自适应适配器（目标 `Vec<T, AOuter>`）。
///
/// 解码：先捕获记录值；若记录根为 `Seq`，则逐元素用元素适配器解码（等价于把记录
/// 重放给元素序列），否则把记录值重放给元素适配器并包成单元素 `Vec`。
///
/// 编码：`PreferOne` 且 `len == 1` 时直接用元素适配器编码（不写序列头）；其余情况
/// （`PreferMany` 或长度不为 1）写为标准序列，逐元素使用元素适配器。
///
/// `initial_value` 转发内层：内层有初值时包成单元素 `Vec<T, AOuter>`。
/// `Alloc = AOuter`（与容器适配器一致），元素适配器通过 `AdapterDecode<AOuter, T>`
/// 投影。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{replay_into, OneOrMany, Recording, Value};
/// use abs_denco::message::{
///     adapters::Same, DecodeCtx, DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy,
///     TrDecode, UnknownPolicy,
/// };
/// use std::alloc::Global;
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let recording = Recording::from_value(&Value::<Global>::Seq(vec![
///     Value::U64(1),
///     Value::U64(2),
/// ]));
/// let decoder = <OneOrMany<Same> as TrDecode<Vec<u32>>>::decoder_with_ctx(
///     DecodeCtx::value(config, Global),
/// );
/// let value: Vec<u32> = replay_into(decoder, &recording).expect("Seq 应逐元素解码");
/// assert_eq!(value, vec![1u32, 2u32]);
/// ```
pub struct OneOrMany<A, F = PreferOne> {
    marker_: PhantomData<fn() -> (A, F)>,
}

/// `OneOrMany` 的捕获解码器。
struct OneOrManyDecoder_<T, A, C>
where
    C: TrDecodeCtx,
{
    ctx_: C,
    capture_: CaptureDecoder_<C::Alloc, C::Provider>,
    output_: Option<Vec<T, C::Alloc>>,
    marker_: PhantomData<fn() -> A>,
}

impl<T, A, C> OneOrManyDecoder_<T, A, C>
where
    C: TrDecodeCtx,
    A: AdapterDecode<C::Alloc, T>,
{
    fn new_(ctx: C) -> Self {
        let capture_ = CaptureDecoder_::new_(ctx.provider(), ctx.dynamic_budget());
        OneOrManyDecoder_ {
            ctx_: ctx,
            capture_,
            output_: None,
            marker_: PhantomData,
        }
    }

    /// 用一个元素适配器解码单个节点并压入输出（失败则返回带偏移的错误）。
    fn decode_element_(
        &self,
        out: &mut Vec<T, C::Alloc>,
        node: NodeRef_<'_, C::Alloc>,
    ) -> Result<(), TrMessageError> {
        let child_ctx = <A as AdapterDecode<C::Alloc, T>>::decode_ctx(&self.ctx_);
        let decoder = <A as TrDecode<T>>::decoder_with_ctx(child_ctx);
        let value = replay_node_ref_(decoder, node)?;
        out.push(value);
        Ok(())
    }
}

impl<T, A, C> TrMessageDecoder for OneOrManyDecoder_<T, A, C>
where
    C: TrDecodeCtx,
    A: AdapterDecode<C::Alloc, T>,
{
    type Output = Vec<T, C::Alloc>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        self.capture_.start_action_()
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        let action = self.capture_.feed_(event)?;
        if action != DecodeAction::Done {
            return Ok(action);
        }
        let Some(recording) = self.capture_.take_recording_() else {
            return Err(TrMessageError::UnexpectedToken);
        };
        let root = NodeRef_::Rec_(recording.root()).resolve_();
        let alloc = self.ctx_.provider().alloc();
        let mut out: Vec<T, C::Alloc> = Vec::new_in(alloc);
        if let Some(items) = root.seq_items_() {
            for index in 0..items.len_() {
                let Some(item) = items.get_(index) else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                self.decode_element_(&mut out, item.resolve_())?;
            }
        } else {
            self.decode_element_(&mut out, root)?;
        }
        self.output_ = Some(out);
        Ok(DecodeAction::Done)
    }

    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

impl<T, AOuter, A, F> TrDecode<Vec<T, AOuter>> for OneOrMany<A, F>
where
    AOuter: Allocator,
    A: AdapterDecode<AOuter, T>,
{
    type Alloc = AOuter;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = Vec<T, AOuter>>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        OneOrManyDecoder_::<T, A, C>::new_(ctx)
    }

    fn initial_value<C>(ctx: &C) -> Option<Vec<T, AOuter>>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        let child_ctx = <A as AdapterDecode<AOuter, T>>::decode_ctx(ctx);
        let initial = <A as TrDecode<T>>::initial_value(&child_ctx)?;
        let alloc = ctx.provider().alloc();
        let mut out: Vec<T, AOuter> = Vec::new_in(alloc);
        out.push(initial);
        Some(out)
    }
}

impl<Outer: Allocator, T, A, F> AdapterDecode<Outer, Vec<T, Outer>> for OneOrMany<A, F>
where
    A: AdapterDecode<Outer, T>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = C;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        parent.clone()
    }
}

/// `OneOrMany` / `VecSkipError` 共用的序列编码状态。
enum SeqEncState_<D> {
    /// 尚未发出首个动作。
    Start_,
    /// 已发 `WriteSeqBegin`，准备下一个元素。
    Next_,
    /// 正在驱动当前元素子机。
    Child_(D),
    /// 已发 `WriteSeqEnd`，下一步返回 `Done`。
    End_,
    /// 已完成。
    Done_,
}

/// `Vec<T, AOuter>` 的逐元素编码器（可选 `PreferOne` 单值模式）。
struct OneOrManyEncoder_<'v, T, AOuter, D, F>
where
    T: 'v,
    AOuter: Allocator,
{
    data_: &'v Vec<T, AOuter>,
    config_: MessageConfig,
    factory_: F,
    state_: SeqEncState_<D>,
    offset_: usize,
    prefer_one_: bool,
    single_: bool,
}

impl<'v, T, AOuter, D, F> OneOrManyEncoder_<'v, T, AOuter, D, F>
where
    T: 'v,
    AOuter: Allocator,
{
    fn new_(
        data_: &'v Vec<T, AOuter>,
        config_: MessageConfig,
        factory_: F,
        prefer_one_: bool,
    ) -> Self {
        OneOrManyEncoder_ {
            data_,
            config_,
            factory_,
            state_: SeqEncState_::Start_,
            offset_: 0usize,
            prefer_one_,
            single_: false,
        }
    }
}

impl<'v, T, AOuter, D, F> TrMessageEncoder<'v> for OneOrManyEncoder_<'v, T, AOuter, D, F>
where
    T: 'v,
    AOuter: Allocator,
    D: TrMessageEncoder<'v, Value = T>,
    F: Fn(&'v T, MessageConfig) -> D,
{
    type Value = Vec<T, AOuter>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        loop {
            let state = core::mem::replace(&mut self.state_, SeqEncState_::Done_);
            match state {
                SeqEncState_::Start_ => {
                    if self.prefer_one_ && self.data_.len() == 1usize {
                        self.single_ = true;
                        let child = (self.factory_)(&self.data_[0], self.config_);
                        self.state_ = SeqEncState_::Child_(child);
                        continue;
                    }
                    self.single_ = false;
                    self.state_ = SeqEncState_::Next_;
                    return EncodeAction::WriteSeqBegin {
                        count: self.data_.len(),
                    };
                }
                SeqEncState_::Next_ => {
                    if self.offset_ >= self.data_.len() {
                        self.state_ = SeqEncState_::End_;
                        return EncodeAction::WriteSeqEnd;
                    }
                    let child = (self.factory_)(&self.data_[self.offset_], self.config_);
                    self.state_ = SeqEncState_::Child_(child);
                    continue;
                }
                SeqEncState_::Child_(mut child) => {
                    let action = child.next();
                    if matches!(action, EncodeAction::Done) {
                        if self.single_ {
                            self.state_ = SeqEncState_::Done_;
                            return EncodeAction::Done;
                        }
                        self.offset_ = self.offset_.saturating_add(1usize);
                        self.state_ = SeqEncState_::Next_;
                        continue;
                    }
                    self.state_ = SeqEncState_::Child_(child);
                    return action;
                }
                SeqEncState_::End_ => {
                    self.state_ = SeqEncState_::Done_;
                    return EncodeAction::Done;
                }
                SeqEncState_::Done_ => return EncodeAction::Done,
            }
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if let SeqEncState_::Child_(child) = &mut self.state_ {
            child.ack(ack);
        }
    }
}

impl<T, AOuter, A> TrEncode<Vec<T, AOuter>> for OneOrMany<A, PreferOne>
where
    AOuter: Allocator,
    A: TrEncode<T>,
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
        let factory =
            |element: &'v T, cfg: MessageConfig| <A as TrEncode<T>>::encoder_with_ctx(element, cfg);
        OneOrManyEncoder_::new_(value, config, factory, true)
    }
}

impl<T, AOuter, A> TrEncode<Vec<T, AOuter>> for OneOrMany<A, PreferMany>
where
    AOuter: Allocator,
    A: TrEncode<T>,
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
        let factory =
            |element: &'v T, cfg: MessageConfig| <A as TrEncode<T>>::encoder_with_ctx(element, cfg);
        OneOrManyEncoder_::new_(value, config, factory, false)
    }
}

/// 出错时回退到初值的适配器。
///
/// 解码时先经 `NeedAny` 捕获一个 `Recording`，把记录值重放给内层适配器 `A`；若重放
/// 失败，则回退为 `<A as TrDecode<T>>::initial_value(&ctx)`，若内层没有初值再使用
/// `T::default()`。捕获阶段的错误（含缓冲预算超限）直接传播，不触发回退。
///
/// `initial_value` 转发内层；编码委托内层；`AdapterDecode` 转发内层的子上下文投影，
/// 因此 `Alloc = A::Alloc`。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{replay_into, DefaultOnError, Recording, Value};
/// use abs_denco::message::{
///     adapters::Same, DecodeCtx, DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy,
///     TrDecode, UnknownPolicy,
/// };
/// use std::alloc::Global;
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// // 记录的是字符串，无法解码为 u32，因此回退到 `u32::default()`。
/// let recording = Recording::from_value(&Value::<Global>::String(
///     abs_denco::dynamic::string_in("not-a-number", Global),
/// ));
/// let decoder = <DefaultOnError<Same> as TrDecode<u32>>::decoder_with_ctx(
///     DecodeCtx::value(config, Global),
/// );
/// let value: u32 = replay_into(decoder, &recording).expect("失败应回退到 default");
/// assert_eq!(value, 0u32);
/// ```
pub struct DefaultOnError<A> {
    marker_: PhantomData<fn() -> A>,
}

/// `DefaultOnError` 的捕获解码器。
struct DefaultOnErrorDecoder_<T, A, C>
where
    C: TrDecodeCtx,
{
    ctx_: C,
    capture_: CaptureDecoder_<C::Alloc, C::Provider>,
    output_: Option<T>,
    marker_: PhantomData<fn() -> A>,
}

impl<T, A, C> DefaultOnErrorDecoder_<T, A, C>
where
    C: TrDecodeCtx,
{
    fn new_(ctx: C) -> Self {
        let capture_ = CaptureDecoder_::new_(ctx.provider(), ctx.dynamic_budget());
        DefaultOnErrorDecoder_ {
            ctx_: ctx,
            capture_,
            output_: None,
            marker_: PhantomData,
        }
    }
}

impl<T, A, C> TrMessageDecoder for DefaultOnErrorDecoder_<T, A, C>
where
    C: TrDecodeCtx,
    A: TrDecode<T, Alloc = C::Alloc>,
    T: Default,
{
    type Output = T;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        self.capture_.start_action_()
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        let action = self.capture_.feed_(event)?;
        if action != DecodeAction::Done {
            return Ok(action);
        }
        let Some(recording) = self.capture_.take_recording_() else {
            return Err(TrMessageError::UnexpectedToken);
        };
        let decoder = <A as TrDecode<T>>::decoder_with_ctx(self.ctx_.clone());
        let value = match replay_into(decoder, &recording) {
            Ok(value) => value,
            Err(_) => <A as TrDecode<T>>::initial_value(&self.ctx_).unwrap_or_default(),
        };
        self.output_ = Some(value);
        Ok(DecodeAction::Done)
    }

    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.output_.take() {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

impl<T, A> TrDecode<T> for DefaultOnError<A>
where
    A: TrDecode<T>,
    T: Default,
{
    type Alloc = <A as TrDecode<T>>::Alloc;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        DefaultOnErrorDecoder_::<T, A, C>::new_(ctx)
    }

    fn initial_value<C>(ctx: &C) -> Option<T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        <A as TrDecode<T>>::initial_value(ctx)
    }
}

impl<T, A> TrEncode<T> for DefaultOnError<A>
where
    A: TrEncode<T>,
{
    fn encoder_with_ctx<'v, C>(value: &'v T, ctx: C) -> impl TrMessageEncoder<'v, Value = T>
    where
        C: TrEncodeCtx,
        T: 'v,
    {
        <A as TrEncode<T>>::encoder_with_ctx(value, ctx)
    }
}

impl<Outer: Allocator, T, A> AdapterDecode<Outer, T> for DefaultOnError<A>
where
    A: AdapterDecode<Outer, T>,
    T: Default,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = <A as AdapterDecode<Outer, T>>::Ctx<C>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        <A as AdapterDecode<Outer, T>>::decode_ctx(parent)
    }
}

/// 跳过失败元素的序列适配器（目标 `Vec<T, AOuter>`）。
///
/// 解码：以 `NeedSeqBegin` 开始，随后每个元素经 `NeedAnyElemOrEnd` 捕获为
/// `Recording` 并重放给元素适配器；单元素解码失败则跳过该元素，成功元素按原顺序
/// 保留。捕获阶段的错误（含缓冲预算超限）直接传播。编码为逐元素使用元素适配器的
/// 标准序列；`initial_value` 无缺省值（`None`）。
///
/// `Alloc = AOuter`，元素适配器通过 `AdapterDecode<AOuter, T>` 投影。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{replay_into, Recording, Value, VecSkipError};
/// use abs_denco::message::{
///     adapters::Same, DecodeCtx, DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy,
///     TrDecode, UnknownPolicy,
/// };
/// use std::alloc::Global;
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// // 中间元素是字符串，解码为 u32 失败，被跳过。
/// let recording = Recording::from_value(&Value::<Global>::Seq(vec![
///     Value::U64(1),
///     Value::String(abs_denco::dynamic::string_in("bad", Global)),
///     Value::U64(3),
/// ]));
/// let decoder = <VecSkipError<Same> as TrDecode<Vec<u32>>>::decoder_with_ctx(
///     DecodeCtx::value(config, Global),
/// );
/// let value: Vec<u32> = replay_into(decoder, &recording).expect("序列应解码成功");
/// assert_eq!(value, vec![1u32, 3u32]);
/// ```
pub struct VecSkipError<A> {
    marker_: PhantomData<fn() -> A>,
}

/// `VecSkipError` 的逐元素状态。
enum VsState_<A: Allocator, P: AllocProvider<A>> {
    /// 尚未收到 `SeqBegin`。
    Start_,
    /// 位于元素之间：等待下一个元素事件或 `SeqEnd`。
    Between_ {
        /// 元素开始前的 `SourceSpan`（动态动作下）。
        pending_span_: Option<SourceSpan>,
    },
    /// 正在捕获当前元素。
    Element_ {
        /// 元素捕获器。
        capture_: CaptureDecoder_<A, P>,
    },
    /// 已收到 `SeqEnd`。
    Done_,
}

/// `VecSkipError` 的捕获解码器。
struct VecSkipErrorDecoder_<T, A, C>
where
    C: TrDecodeCtx,
{
    ctx_: C,
    state_: VsState_<C::Alloc, C::Provider>,
    out_: Option<Vec<T, C::Alloc>>,
    marker_: PhantomData<fn() -> A>,
}

impl<T, A, C> VecSkipErrorDecoder_<T, A, C>
where
    C: TrDecodeCtx,
    A: AdapterDecode<C::Alloc, T>,
{
    fn new_(ctx: C) -> Self {
        VecSkipErrorDecoder_ {
            ctx_: ctx,
            state_: VsState_::Start_,
            out_: None,
            marker_: PhantomData,
        }
    }

    /// 元素捕获完成后重放给元素适配器；失败则跳过（不产生错误）。
    fn finish_element_(
        &mut self,
        capture_: &mut CaptureDecoder_<C::Alloc, C::Provider>,
    ) -> Result<(), TrMessageError> {
        let Some(recording) = capture_.take_recording_() else {
            return Err(TrMessageError::UnexpectedToken);
        };
        let child_ctx = <A as AdapterDecode<C::Alloc, T>>::decode_ctx(&self.ctx_);
        let decoder = <A as TrDecode<T>>::decoder_with_ctx(child_ctx);
        if let Ok(value) = replay_node_(decoder, recording.root())
            && let Some(out) = self.out_.as_mut()
        {
            out.push(value);
        }
        Ok(())
    }
}

impl<T, A, C> TrMessageDecoder for VecSkipErrorDecoder_<T, A, C>
where
    C: TrDecodeCtx,
    A: AdapterDecode<C::Alloc, T>,
{
    type Output = Vec<T, C::Alloc>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        let state = core::mem::replace(&mut self.state_, VsState_::Done_);
        match state {
            VsState_::Start_ => {
                if !matches!(event, TokenEvent::SeqBegin { .. }) {
                    return Err(TrMessageError::UnexpectedToken);
                }
                let alloc = self.ctx_.provider().alloc();
                self.out_ = Some(Vec::new_in(alloc));
                self.state_ = VsState_::Between_ {
                    pending_span_: None,
                };
                Ok(DecodeAction::NeedAnyElemOrEnd)
            }
            VsState_::Between_ { pending_span_ } => match event {
                TokenEvent::SourceSpan { start, end } => {
                    self.state_ = VsState_::Between_ {
                        pending_span_: Some(SourceSpan { start, end }),
                    };
                    Ok(DecodeAction::NeedAnyElemOrEnd)
                }
                TokenEvent::SeqEnd => {
                    self.state_ = VsState_::Done_;
                    Ok(DecodeAction::Done)
                }
                TokenEvent::Value { .. }
                | TokenEvent::Null
                | TokenEvent::SeqBegin { .. }
                | TokenEvent::MapBegin { .. } => {
                    let mut capture_ =
                        CaptureDecoder_::new_(self.ctx_.provider(), self.ctx_.dynamic_budget());
                    if let Some(span) = pending_span_ {
                        let _ = capture_.feed_(TokenEvent::SourceSpan {
                            start: span.start,
                            end: span.end,
                        })?;
                    }
                    let action = capture_.feed_(event)?;
                    if action == DecodeAction::Done {
                        self.finish_element_(&mut capture_)?;
                        self.state_ = VsState_::Between_ {
                            pending_span_: None,
                        };
                        Ok(DecodeAction::NeedAnyElemOrEnd)
                    } else {
                        self.state_ = VsState_::Element_ { capture_ };
                        Ok(action)
                    }
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            VsState_::Element_ { mut capture_ } => {
                let action = capture_.feed_(event)?;
                if action == DecodeAction::Done {
                    self.finish_element_(&mut capture_)?;
                    self.state_ = VsState_::Between_ {
                        pending_span_: None,
                    };
                    Ok(DecodeAction::NeedAnyElemOrEnd)
                } else {
                    self.state_ = VsState_::Element_ { capture_ };
                    Ok(action)
                }
            }
            VsState_::Done_ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(mut self) -> Result<Self::Output, Self> {
        if matches!(self.state_, VsState_::Done_)
            && let Some(out) = self.out_.take()
        {
            return Ok(out);
        }
        Err(self)
    }
}

impl<T, AOuter, A> TrDecode<Vec<T, AOuter>> for VecSkipError<A>
where
    AOuter: Allocator,
    A: AdapterDecode<AOuter, T>,
{
    type Alloc = AOuter;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = Vec<T, AOuter>>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        VecSkipErrorDecoder_::<T, A, C>::new_(ctx)
    }
}

impl<T, AOuter, A> TrEncode<Vec<T, AOuter>> for VecSkipError<A>
where
    AOuter: Allocator,
    A: TrEncode<T>,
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
        let factory =
            |element: &'v T, cfg: MessageConfig| <A as TrEncode<T>>::encoder_with_ctx(element, cfg);
        OneOrManyEncoder_::new_(value, config, factory, false)
    }
}

impl<Outer: Allocator, T, A> AdapterDecode<Outer, Vec<T, Outer>> for VecSkipError<A>
where
    A: AdapterDecode<Outer, T>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = C;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        parent.clone()
    }
}
