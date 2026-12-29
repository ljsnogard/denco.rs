//! 数组 `[A; N]` 适配器：把 `[T; N]` 的每个元素交给适配器 `A`。
//!
//! 编码对应 `[A; N]` for `[T; N]`，解码对应 `[A; N]` for `[T; N]`；语法示例：
//! `#[denco(as = [Hex; 4])] digest: [[u8; 4]; 4]`、`#[denco(as = [DisplayFromStr; 2])]
//! pair: [u16; 2]`。
//!
//! # 动作与事件
//!
//! - 编码：`WriteSeqBegin { count: N }` → 每个元素用 `A` 的子 generator →
//!   `WriteSeqEnd`；元素动作直接借用源数组元素，不缓冲。
//! - 解码：`NeedSeqBegin` → 逐元素 `NeedElemOrEnd { elem, allow_null: true }`；
//!   收满 `N` 个元素后返回 `NeedSeqEnd`（不再请求额外元素），收到 `SeqEnd` 后
//!   完成。`SeqBegin { count: Some(c) }` 与 `N` 不符、元素不足或多余均报
//!   [`TrMessageError::CountMismatch`]（多余元素由 token 层按 `NeedSeqEnd` 校验
//!   报错）。
//! - 元素 `Option<A>` 允许显式 null（元素请求 `allow_null: true`）；非可选元素
//!   收到 null 由元素子机报错。
//! - `initial_value` 返回 `None`。
//!
//! # allocator 与子上下文
//!
//! `TrDecode::Alloc` 与元素适配器对齐（`<A as TrDecode<T>>::Alloc`）：叶子元素
//! （如 `[Hex; N]`、`[DisplayFromStr; N]`）为 `Global`；自定义 allocator 容器
//! 元素（如 `[Vec<Hex>; N]` 目标 `[Vec<Vec<u8>, AOuter>; N]`）沿用 `AOuter`。
//! `AdapterDecode<Outer, [T; N]>` 委托 `A` 的上下文投影（`Ctx = A::Ctx<C>`）。
//!
//! # Examples
//!
//! ```
//! use abs_denco::adapters::DisplayFromStr;
//! use abs_denco::message::{
//!     DuplicatePolicy, EncodeAck, EncodeAction, EncodeValue, MessageConfig, OptionRepr,
//!     OrderPolicy, TokenKind, TrEncode, TrEncodeCtx, TrMessageEncoder, UnknownPolicy,
//! };
//!
//! let config = MessageConfig {
//!     order: OrderPolicy::Any,
//!     unknown: UnknownPolicy::Error,
//!     duplicate: DuplicatePolicy::Error,
//!     option_repr: OptionRepr::Absent,
//! };
//! let values: [u16; 2] = [7u16, 8u16];
//! let mut generator =
//!     <[DisplayFromStr; 2] as TrEncode<[u16; 2]>>::encoder_with_ctx(&values, config);
//! assert_eq!(generator.next(), EncodeAction::WriteSeqBegin { count: 2 });
//! generator.ack(EncodeAck::SeqBegin);
//! assert_eq!(
//!     generator.next(),
//!     EncodeAction::WriteValue {
//!         kind: TokenKind::String,
//!         value: EncodeValue::OwnedString("7".into()),
//!     }
//! );
//! generator.ack(EncodeAck::Value);
//! assert_eq!(
//!     generator.next(),
//!     EncodeAction::WriteValue {
//!         kind: TokenKind::String,
//!         value: EncodeValue::OwnedString("8".into()),
//!     }
//! );
//! generator.ack(EncodeAck::Value);
//! assert_eq!(generator.next(), EncodeAction::WriteSeqEnd);
//! generator.ack(EncodeAck::SeqEnd);
//! assert_eq!(generator.next(), EncodeAction::Done);
//! ```

use alloc::vec::Vec as AllocVec;
use core::alloc::Allocator;

use crate::message::{
    AdapterDecode, AllocProvider, MessageConfig, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx,
    TrMessageDecoder, TrMessageEncoder, TrMessageError,
};

use super::seq_::{SeqDecoder_, SeqEncoder_, SeqSink_};

/// 定长数组的序列解码缓冲 sink：用父 allocator 的 `Vec<T, AOuter>` 暂存，
/// 收尾时校验长度并转成 `[T; N]`。
struct ArraySink_<T, AOuter: Allocator, const N: usize> {
    alloc_: Option<AOuter>,
    buffer_: Option<AllocVec<T, AOuter>>,
}

impl<T, AOuter: Allocator, const N: usize> ArraySink_<T, AOuter, N> {
    fn new_(alloc_: AOuter) -> Self {
        ArraySink_ {
            alloc_: Some(alloc_),
            buffer_: None,
        }
    }
}

impl<T, AOuter: Allocator, const N: usize> SeqSink_<T> for ArraySink_<T, AOuter, N> {
    type Output = [T; N];

    fn begin_(&mut self, count: Option<usize>) -> Result<(), TrMessageError> {
        if let Some(count) = count
            && count != N
        {
            return Err(TrMessageError::CountMismatch);
        }
        let alloc = self.alloc_.take().ok_or(TrMessageError::UnexpectedToken)?;
        self.buffer_ = Some(AllocVec::new_in(alloc));
        Ok(())
    }

    fn push_(&mut self, value: T) -> Result<(), TrMessageError> {
        let buffer = self
            .buffer_
            .as_mut()
            .ok_or(TrMessageError::UnexpectedToken)?;
        if buffer.len() >= N {
            return Err(TrMessageError::CountMismatch);
        }
        buffer.push(value);
        Ok(())
    }

    fn elements_full_(&self) -> bool {
        self.buffer_
            .as_ref()
            .is_some_and(|buffer| buffer.len() == N)
    }

    fn finish_(self) -> Result<Self::Output, TrMessageError> {
        let buffer = self.buffer_.ok_or(TrMessageError::UnexpectedToken)?;
        if buffer.len() != N {
            return Err(TrMessageError::CountMismatch);
        }
        <[T; N]>::try_from(buffer).map_err(|_| TrMessageError::CountMismatch)
    }
}

impl<A, T, const N: usize> TrEncode<[T; N]> for [A; N]
where
    A: TrEncode<T>,
{
    fn encoder_with_ctx<'v, C>(
        value: &'v [T; N],
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = [T; N]>
    where
        C: TrEncodeCtx,
        [T; N]: 'v,
    {
        let config = ctx.message_config();
        let slice: &'v [T] = value.as_slice();
        let factory = |element: &'v T, config: MessageConfig| {
            <A as TrEncode<T>>::encoder_with_ctx(element, config)
        };
        SeqEncoder_::<[T; N], T, _, _, _>::new_(N, slice.iter(), config, factory)
    }
}

impl<A, T, const N: usize> TrDecode<[T; N]> for [A; N]
where
    A: AdapterDecode<<A as TrDecode<T>>::Alloc, T>,
{
    type Alloc = <A as TrDecode<T>>::Alloc;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = [T; N]>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        let alloc = ctx.provider().alloc();
        let parent = ctx;
        let factory = move || {
            let child_ctx = <A as AdapterDecode<<A as TrDecode<T>>::Alloc, T>>::decode_ctx(&parent);
            <A as TrDecode<T>>::decoder_with_ctx(child_ctx)
        };
        SeqDecoder_::new_(
            factory,
            ArraySink_::<T, <A as TrDecode<T>>::Alloc, N>::new_(alloc),
        )
    }
}

impl<Outer: Allocator, A, T, const N: usize> AdapterDecode<Outer, [T; N]> for [A; N]
where
    A: AdapterDecode<Outer, T>,
    A: AdapterDecode<<A as TrDecode<T>>::Alloc, T>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = <A as AdapterDecode<Outer, T>>::Ctx<C>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        <A as AdapterDecode<Outer, T>>::decode_ctx(parent)
    }
}
