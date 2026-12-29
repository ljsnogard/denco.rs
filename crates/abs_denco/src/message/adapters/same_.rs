//! `Same` 适配器：使用类型自身的 `TrEncode` / `TrDecode` 实现。
//!
//! 用于属性里的 `_` 占位（例如 `BTreeMap<_, Vec<DisplayFromStr>>`）以及需要
//! 显式经适配器协议走自身 codec 的位置。

use core::alloc::Allocator;

use crate::message::{
    AdapterDecode, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx, TrMessageDecoder, TrMessageEncoder,
};

/// 使用目标类型自身 `TrEncode` / `TrDecode` 实现的适配器。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{MessageConfig, TrEncode, TrEncodeCtx};
/// use abs_denco::message::{DuplicatePolicy, OptionRepr, OrderPolicy, UnknownPolicy};
/// use abs_denco::message::adapters::Same;
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let _generator = <Same as TrEncode<u16>>::encoder_with_ctx(&7u16, config);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Same;

impl<T: TrEncode<T> + ?Sized> TrEncode<T> for Same {
    fn encoder_with_ctx<'v, C>(value: &'v T, ctx: C) -> impl TrMessageEncoder<'v, Value = T>
    where
        C: TrEncodeCtx,
        T: 'v,
    {
        <T as TrEncode<T>>::encoder_with_ctx(value, ctx)
    }
}

impl<T: TrDecode<T>> TrDecode<T> for Same {
    type Alloc = T::Alloc;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        <T as TrDecode<T>>::decoder_with_ctx(ctx)
    }

    fn initial_value<C>(ctx: &C) -> Option<T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        <T as TrDecode<T>>::initial_value(ctx)
    }
}

impl<Outer: Allocator, T> AdapterDecode<Outer, T> for Same
where
    T: TrDecode<T, Alloc = Outer>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = C;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        parent.clone()
    }
}
