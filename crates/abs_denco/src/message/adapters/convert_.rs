//! 经中间表示类型转换的适配器：[`FromInto`] 与 [`TryFromInto`]。
//!
//! 编码方向把目标值转换成中间表示 `R`，用 `R` 自身的 codec 产生 wire 动作；
//! 由于临时表示是局部构造的，子 generator 在 `encoder_with_ctx` 内被驱动到
//! `Done`，动作经 [`EncodeAction::into_owned`] 缓冲后交给重放 generator（见
//! 内部模块 `owned_actions_`）。解码方向委托 `R` 的子机，完成后转换回目标类型。
//!
//! # 子上下文策略
//!
//! `R` 在字段位置需要能由父上下文构造解码子机，因此 [`AdapterDecode`] 对
//! `FromInto<R>` / `TryFromInto<R>` 要求 `R::Alloc = Global`，并把任意父上下文
//! 投影为 `DecodeCtx<Global, DefaultProvider>`。这覆盖所有内置标量与默认
//! allocator 容器（`String`、`Vec<u8>`、`BTreeMap` 等）；需要自定义 allocator 的
//! 中间表示不能直接放在字段适配器位置。

use core::{alloc::Allocator, marker::PhantomData};

use crate::allocator::Global;
use crate::message::{
    AdapterDecode, DecodeAction, DecodeCtx, DefaultProvider, EncodeAction, TagWidth, TokenEvent,
    TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx, TrMessageDecoder, TrMessageEncoder,
    TrMessageError,
};

use super::owned_actions_::{OwnedActionsEncoder_, collect_owned_actions_};

/// 经中间表示 `R` 做**无损**双向转换的适配器。
///
/// # 转换方向
///
/// - **编码**：`T: Clone + Into<R>`，`R: TrEncode<R>`。先把 `T` 克隆并转成
///   `R`，再驱动 `R` 的 generator 到 `Done`，把动作 `into_owned()` 缓冲后重放。
/// - **解码**：`R: TrDecode<R> + Into<T>`。委托 `R` 的 parser，完成时经
///   `Into<T>` 转换。
/// - **缺省值**：转发 `R` 的 `initial_value` 并 `Into::into` 转换。
/// - **allocator**：`TrDecode::Alloc = R::Alloc`；字段位置的
///   [`AdapterDecode`] 要求 `R::Alloc = Global` 并投影 Global 子上下文（见模块
///   文档）。直接调用 `TrDecode::decoder_with_ctx` 时可用任意与 `R::Alloc` 一致
///   的上下文。
///
/// # 成本
///
/// 编码对每个值缓冲一份临时表示及其全部 owned 动作（§8 的 owned 动作缓冲）；
/// 不引入 `unsafe`、自引用或格式副作用预执行。
///
/// # Examples
///
/// ```
/// use abs_denco::adapters::FromInto;
/// use abs_denco::message::{
///     DuplicatePolicy, EncodeAck, EncodeAction, MessageConfig, OptionRepr, OrderPolicy,
///     TrEncode, TrEncodeCtx, TrMessageEncoder, UnknownPolicy,
/// };
///
/// /// wire 上写 `u32`、目标类型是 `Port`。
/// #[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// struct Port(u16);
/// impl From<Port> for u32 {
///     fn from(port: Port) -> u32 {
///         u32::from(port.0)
///     }
/// }
/// impl From<u32> for Port {
///     fn from(value: u32) -> Port {
///         Port(value as u16)
///     }
/// }
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let mut generator = <FromInto<u32> as TrEncode<Port>>::encoder_with_ctx(&Port(7), config);
/// assert_eq!(
///     generator.next(),
///     EncodeAction::WriteValue {
///         kind: abs_denco::message::TokenKind::U32,
///         value: abs_denco::message::EncodeValue::U32(7),
///     }
/// );
/// generator.ack(EncodeAck::Value);
/// assert_eq!(generator.next(), EncodeAction::Done);
/// ```
pub struct FromInto<R>(PhantomData<fn() -> R>);

impl<R> Clone for FromInto<R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R> Copy for FromInto<R> {}

impl<R> Default for FromInto<R> {
    fn default() -> Self {
        FromInto(PhantomData)
    }
}

impl<R> core::fmt::Debug for FromInto<R> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("FromInto")
    }
}

impl<T, R> TrEncode<T> for FromInto<R>
where
    T: Clone + Into<R>,
    R: TrEncode<R>,
{
    fn encoder_with_ctx<'v, C>(value: &'v T, ctx: C) -> impl TrMessageEncoder<'v, Value = T>
    where
        C: TrEncodeCtx,
        T: 'v,
    {
        let config = ctx.message_config();
        let repr: R = value.clone().into();
        let generator = <R as TrEncode<R>>::encoder_with_ctx(&repr, config);
        let actions = collect_owned_actions_(generator);
        OwnedActionsEncoder_::<'v, T>::new_(actions)
    }
}

impl<T, R> TrDecode<T> for FromInto<R>
where
    R: TrDecode<R> + Into<T>,
{
    type Alloc = R::Alloc;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        let child = <R as TrDecode<R>>::decoder_with_ctx(ctx);
        ConvertDecoder_::<T, R, _, _>::new_(child, |repr: R| Ok(repr.into()))
    }

    fn initial_value<C>(ctx: &C) -> Option<T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        <R as TrDecode<R>>::initial_value(ctx).map(Into::into)
    }
}

impl<Outer: Allocator, T, R> AdapterDecode<Outer, T> for FromInto<R>
where
    R: TrDecode<R, Alloc = Global> + Into<T>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        // 继承父上下文的动态/回溯预算。
        DecodeCtx::default_alloc(parent.message_config())
            .with_dynamic_budget(parent.dynamic_budget())
    }
}

/// 经中间表示 `R` 做**可失败**双向转换的适配器。
///
/// # 转换方向与错误
///
/// - **编码**：`T: Clone + TryInto<R>`，`R: TrEncode<R>`。转换成功时与
///   [`FromInto`] 一样缓冲并重放 `R` 的 owned 动作；转换失败时第一个动作是
///   `EncodeAction::Fail(TrMessageError::validation_failed("TryFromInto"))`。
/// - **解码**：`R: TrDecode<R> + TryInto<T>`。`R` 子机完成后尝试转换；失败返回
///   `TrMessageError::validation_failed("TryFromInto")`（在 `on_event` 中上报，
///   因为 `finish` 不能返回 `TrMessageError`）。
/// - **缺省值**：转发 `R` 的 `initial_value`，只有 `try_into()` 成功才返回
///   `Some(T)`。
/// - **allocator** 与 **成本**：同 [`FromInto`]。
///
/// 错误种类选择 `ValidationFailed` 而非 `Unsupported`：转换失败是值级语义错误
/// （同一通道与类型下合法值可以成功），与 issue #28 的错误分类一致。
///
/// # Examples
///
/// ```
/// use abs_denco::adapters::TryFromInto;
/// use abs_denco::message::{
///     DuplicatePolicy, EncodeAck, EncodeAction, MessageConfig, OptionRepr, OrderPolicy,
///     TrEncode, TrEncodeCtx, TrMessageEncoder, UnknownPolicy,
/// };
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// // 目标 `u8` 经 `u32` 往返；`u8: TryInto<u32>` 与 `u32: TryInto<u8>` 都成立。
/// let mut generator = <TryFromInto<u32> as TrEncode<u8>>::encoder_with_ctx(&7u8, config);
/// assert_eq!(
///     generator.next(),
///     EncodeAction::WriteValue {
///         kind: abs_denco::message::TokenKind::U32,
///         value: abs_denco::message::EncodeValue::U32(7),
///     }
/// );
/// generator.ack(EncodeAck::Value);
/// assert_eq!(generator.next(), EncodeAction::Done);
/// ```
pub struct TryFromInto<R>(PhantomData<fn() -> R>);

impl<R> Clone for TryFromInto<R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R> Copy for TryFromInto<R> {}

impl<R> Default for TryFromInto<R> {
    fn default() -> Self {
        TryFromInto(PhantomData)
    }
}

impl<R> core::fmt::Debug for TryFromInto<R> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("TryFromInto")
    }
}

impl<T, R> TrEncode<T> for TryFromInto<R>
where
    T: Clone + TryInto<R>,
    R: TrEncode<R>,
{
    fn encoder_with_ctx<'v, C>(value: &'v T, ctx: C) -> impl TrMessageEncoder<'v, Value = T>
    where
        C: TrEncodeCtx,
        T: 'v,
    {
        let config = ctx.message_config();
        let actions = match value.clone().try_into() {
            Ok(repr) => {
                let generator = <R as TrEncode<R>>::encoder_with_ctx(&repr, config);
                collect_owned_actions_(generator)
            }
            Err(_) => alloc::vec![EncodeAction::Fail(TrMessageError::validation_failed(
                "TryFromInto",
            ))],
        };
        OwnedActionsEncoder_::<'v, T>::new_(actions)
    }
}

impl<T, R> TrDecode<T> for TryFromInto<R>
where
    R: TrDecode<R> + TryInto<T>,
{
    type Alloc = R::Alloc;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        let child = <R as TrDecode<R>>::decoder_with_ctx(ctx);
        ConvertDecoder_::<T, R, _, _>::new_(child, |repr: R| {
            repr.try_into()
                .map_err(|_| TrMessageError::validation_failed("TryFromInto"))
        })
    }

    fn initial_value<C>(ctx: &C) -> Option<T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        <R as TrDecode<R>>::initial_value(ctx).and_then(|repr| repr.try_into().ok())
    }
}

impl<Outer: Allocator, T, R> AdapterDecode<Outer, T> for TryFromInto<R>
where
    R: TrDecode<R, Alloc = Global> + TryInto<T>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        // 继承父上下文的动态/回溯预算。
        DecodeCtx::default_alloc(parent.message_config())
            .with_dynamic_budget(parent.dynamic_budget())
    }
}

/// 委托 `R` 子机、完成后经 `convert_` 转换输出的通用转换状态机。
struct ConvertDecoder_<T, R, D, F> {
    child_: Option<D>,
    got_: Option<T>,
    convert_: F,
    marker_: PhantomData<fn() -> (T, R)>,
}

impl<T, R, D, F> ConvertDecoder_<T, R, D, F>
where
    D: TrMessageDecoder<Output = R>,
    F: Fn(R) -> Result<T, TrMessageError>,
{
    fn new_(child: D, convert: F) -> Self {
        ConvertDecoder_ {
            child_: Some(child),
            got_: None,
            convert_: convert,
            marker_: PhantomData,
        }
    }
}

impl<T, R, D, F> TrMessageDecoder for ConvertDecoder_<T, R, D, F>
where
    D: TrMessageDecoder<Output = R>,
    F: Fn(R) -> Result<T, TrMessageError>,
{
    type Output = T;

    const TAG_WIDTH: TagWidth = D::TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        if self.got_.is_some() {
            return DecodeAction::Done;
        }
        match self.child_.as_ref() {
            Some(child) => child.start(),
            None => DecodeAction::Done,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.got_.is_some() {
            return Err(TrMessageError::UnexpectedToken);
        }
        let action = match self.child_.as_mut() {
            Some(child) => child.on_event(event)?,
            None => return Err(TrMessageError::UnexpectedToken),
        };
        if !matches!(action, DecodeAction::Done) {
            return Ok(action);
        }
        let child = self.child_.take().ok_or(TrMessageError::UnexpectedToken)?;
        let repr = child
            .finish()
            .map_err(|_| TrMessageError::UnexpectedToken)?;
        let value = (self.convert_)(repr)?;
        self.got_ = Some(value);
        Ok(DecodeAction::Done)
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}
