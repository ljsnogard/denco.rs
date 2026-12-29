//! `Check` 校验适配器与 [`Validate`] trait。
//!
//! `Check<V, A = Same>` 在内层适配器 `A` 完成解码后调用校验器 `V`；校验失败返回
//! `TrMessageError::validation_failed(msg)`（`msg` 来自 [`Validate::validate`]）。
//! 编码方向直接委托 `A`（不重复校验；编码侧校验/路径拒绝由后续 Layer 能力承担）。
//!
//! `initial_value` 转发内层并过滤非法初值：只有校验通过的初值才允许字段缺失时
//! 自动填充；`Check` 不会把非法初值静默带入输出。

use core::{alloc::Allocator, marker::PhantomData};

use crate::message::{
    AdapterDecode, DecodeAction, TagWidth, TokenEvent, TrDecode, TrDecodeCtx, TrEncode,
    TrEncodeCtx, TrMessageDecoder, TrMessageEncoder, TrMessageError,
};

use super::same_::Same;

/// 目标类型的值级校验器：在解码完成后对 `T` 执行校验。
///
/// 实现类型通常是零尺寸标记类型（例如 `struct NonEmpty;`），以适配器类型参数的
/// 形式出现在 `Check<V, A>` 中。`validate` 是关联函数（不接收 `self`），返回
/// `Ok(())` 或静态错误消息；错误消息进入
/// [`TrMessageError::validation_failed`]，保持 `TrMessageError` 的 `Copy` 与
/// 稳定语义种类。
///
/// # Examples
///
/// ```
/// use abs_denco::adapters::Validate;
///
/// struct NonEmpty;
/// impl Validate<String> for NonEmpty {
///     fn validate(value: &String) -> Result<(), &'static str> {
///         if value.is_empty() {
///             Err("must not be empty")
///         } else {
///             Ok(())
///         }
///     }
/// }
///
/// assert!(NonEmpty::validate(&String::from("x")).is_ok());
/// assert_eq!(NonEmpty::validate(&String::new()), Err("must not be empty"));
/// ```
pub trait Validate<T> {
    /// 校验 `value`；`Err(message)` 的静态消息会进入校验错误载荷。
    fn validate(value: &T) -> Result<(), &'static str>;
}

/// 在内层适配器 `A` 解码完成后执行 [`Validate`] 校验的适配器。
///
/// # 泛型参数
///
/// - `V`：校验器类型，需实现 `Validate<T>`；
/// - `A`：内层适配器，默认 [`Same`]（使用目标类型自身的 codec）。例如
///   `Check<NonEmpty>` 适配 `String`（自身实现）、`Check<NonEmpty, DisplayFromStr>`
///   先经 `DisplayFromStr` 得到目标值再校验。
///
/// # 行为
///
/// - **编码**：完全委托 `A`（`<Check<V, A> as TrEncode<T>>::encoder_with_ctx`
///   直接调用 `A` 的 generator），不校验、不缓冲。
/// - **解码**：委托 `A` 的子机；子机 `Done` 后先 `finish` 取回值，再调用
///   `V::validate`；失败返回 `TrMessageError::validation_failed(msg)`。子机本身
///   的错误原样传播。
/// - **缺省值**：`A::initial_value` 之后过滤：`V::validate` 失败则返回 `None`
///   （不提供非法缺省值）。
/// - **allocator**：`Alloc = A::Alloc`；`AdapterDecode` 的 `Ctx` 与 A 完全一致
///   （校验本身不分配、不需要新的上下文）。
///
/// # Examples
///
/// ```
/// use core::net::IpAddr;
/// use abs_denco::adapters::{Check, DisplayFromStr, Validate};
/// use abs_denco::message::{
///     DuplicatePolicy, EncodeAck, EncodeAction, EncodeValue, MessageConfig, OptionRepr,
///     OrderPolicy, TokenKind, TrEncode, TrEncodeCtx, TrMessageEncoder, UnknownPolicy,
/// };
///
/// /// 拒绝未指定地址（`0.0.0.0`）。
/// struct NonZero;
/// impl Validate<IpAddr> for NonZero {
///     fn validate(value: &IpAddr) -> Result<(), &'static str> {
///         if value.is_unspecified() {
///             Err("must not be unspecified")
///         } else {
///             Ok(())
///         }
///     }
/// }
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let ip: IpAddr = "127.0.0.1".parse().expect("测试用 IP 合法");
/// let mut generator =
///     <Check<NonZero, DisplayFromStr> as TrEncode<IpAddr>>::encoder_with_ctx(&ip, config);
/// assert_eq!(
///     generator.next(),
///     EncodeAction::WriteValue {
///         kind: TokenKind::String,
///         value: EncodeValue::OwnedString("127.0.0.1".into()),
///     }
/// );
/// generator.ack(EncodeAck::Value);
/// assert_eq!(generator.next(), EncodeAction::Done);
/// ```
pub struct Check<V, A = Same>(PhantomData<fn() -> (V, A)>);

impl<V, A> Clone for Check<V, A> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V, A> Copy for Check<V, A> {}

impl<V, A> Default for Check<V, A> {
    fn default() -> Self {
        Check(PhantomData)
    }
}

impl<V, A> core::fmt::Debug for Check<V, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Check")
    }
}

impl<V, A, T: ?Sized> TrEncode<T> for Check<V, A>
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

impl<V, A, T> TrDecode<T> for Check<V, A>
where
    V: Validate<T>,
    A: TrDecode<T>,
{
    type Alloc = A::Alloc;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        let child = <A as TrDecode<T>>::decoder_with_ctx(ctx);
        CheckDecoder_::<V, T, _>::new_(child)
    }

    fn initial_value<C>(ctx: &C) -> Option<T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        <A as TrDecode<T>>::initial_value(ctx).filter(|value| V::validate(value).is_ok())
    }
}

impl<Outer: Allocator, V, A, T> AdapterDecode<Outer, T> for Check<V, A>
where
    V: Validate<T>,
    A: AdapterDecode<Outer, T>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = <A as AdapterDecode<Outer, T>>::Ctx<C>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        <A as AdapterDecode<Outer, T>>::decode_ctx(parent)
    }
}

/// `Check` 的校验状态机：委托 `A` 的子机，`Done` 后校验。
struct CheckDecoder_<V, T, D> {
    child_: Option<D>,
    got_: Option<T>,
    marker_: PhantomData<fn() -> V>,
}

impl<V, T, D> CheckDecoder_<V, T, D>
where
    D: TrMessageDecoder<Output = T>,
{
    fn new_(child: D) -> Self {
        CheckDecoder_ {
            child_: Some(child),
            got_: None,
            marker_: PhantomData,
        }
    }
}

impl<V, T, D> TrMessageDecoder for CheckDecoder_<V, T, D>
where
    V: Validate<T>,
    D: TrMessageDecoder<Output = T>,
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
        let value = child
            .finish()
            .map_err(|_| TrMessageError::UnexpectedToken)?;
        V::validate(&value).map_err(TrMessageError::validation_failed)?;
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
