//! `adapters::Vec<A>` 容器适配器：把 `Vec<T, AOuter>` 的每个元素交给适配器 `A`。
//!
//! # 为什么是 newtype
//!
//! 本 crate 已为 `Vec<u8, A>` 提供内置 Bytes 叶子 `TrEncode` / `TrDecode`；若直接
//! 为 `Vec<A>` 写容器适配器 impl，会与「`A = u8` 时目标为 `Vec<u8, AOuter>`」的
//! 叶子 impl 冲突（coherence）。因此容器适配器定义在 `abs_denco::adapters::Vec`
//! 下的 newtype 中；用户通过 `use abs_denco::adapters::Vec;` 在属性作用域内使用，
//! 例如 `#[denco(as = Vec<Hex>)] aliases: Vec<Vec<u8>>`。
//!
//! # 目标类型与 allocator 策略
//!
//! `adapters::Vec<A>` 适配目标 `Vec<T, AOuter>`（`AOuter: Allocator`，含默认
//! `Global`）：
//!
//! - `TrDecode::Alloc = AOuter`；元素子机经
//!   `<A as AdapterDecode<AOuter, T>>::decode_ctx` 从父上下文投影（叶子 `A` 投影
//!   Global，容器 `A` 沿用 `AOuter`）。
//! - `AdapterDecode<Outer, Vec<T, Outer>>` 采用**同 allocator** 策略：`Ctx = C`，
//!   克隆父上下文。因此同一类型同时覆盖 Global（`Outer = Global`）与自定义
//!   allocator（`Outer = 自定义 A`），无需 `Seq` / `SeqIn` 双族。
//! - 输出 `Vec` 由 `ctx.provider().alloc()` 分配，元素解码借出的值进入该容器。
//! - 嵌套例子：`Vec<Vec<Hex>>` 适配目标 `Vec<Vec<Vec<u8, AOuter>, AOuter>, AOuter>`
//!   （三层都使用同一个 `AOuter`；`Global` 下即 `Vec<Vec<Vec<u8>>>`）。混合
//!   allocator（内层 Global、外层自定义）不在静态容器策略范围内：`Hex` 的
//!   `Vec<u8, A>` 目标会跟随元素的父上下文 allocator。
//!
//! # 动作与事件
//!
//! - 编码：`WriteSeqBegin { count }` → 每个元素用 `A` 的子 generator →
//!   `WriteSeqEnd`；元素动作直接借用源容器元素，不缓冲。
//! - 解码：`NeedSeqBegin` → 反复 `NeedElemOrEnd { elem, allow_null: true }` →
//!   `SeqEnd`；`allow_null: true` 使 `Vec<Option<A>>` 的元素位置可以收到显式
//!   null（非可选元素收到 null 由元素子机报错）。空序列在 `SeqBegin` 后立即收到
//!   `SeqEnd` 并收尾。
//! - `initial_value` 返回 `None`：缺少 `Vec<T>` 字段不会自动补空向量（需要可缺省
//!   请用 `Option<A>` 字段）。
//!
//! # Examples
//!
//! ```
//! use abs_denco::adapters::{DisplayFromStr, Vec as AdapterVec};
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
//! let values: Vec<u16> = vec![7u16, 8u16];
//! let mut generator = <AdapterVec<DisplayFromStr> as TrEncode<Vec<u16>>>::encoder_with_ctx(
//!     &values,
//!     config,
//! );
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
use core::marker::PhantomData;

use crate::message::{
    AdapterDecode, AllocProvider, MessageConfig, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx,
    TrMessageDecoder, TrMessageEncoder, TrMessageError,
};

use super::seq_::{SeqDecoder_, SeqEncoder_, SeqSink_};

/// 以适配器 `A` 处理每个元素的序列适配器（newtype，避免与内置 `Vec<u8, A>`
/// 叶子 impl 冲突）。
///
/// 目标类型是 `alloc::vec::Vec<T, AOuter>`；详见模块文档。用户写法：
/// `#[denco(as = Vec<Hex>)]`（需 `use abs_denco::adapters::Vec;`）。
pub struct Vec<A>(PhantomData<fn() -> A>);

impl<A> Clone for Vec<A> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<A> Copy for Vec<A> {}

impl<A> Default for Vec<A> {
    fn default() -> Self {
        Vec(PhantomData)
    }
}

impl<A> core::fmt::Debug for Vec<A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Vec")
    }
}

/// `Vec<T, AOuter>` 的序列解码缓冲 sink。
struct VecSink_<T, AOuter: Allocator> {
    alloc_: Option<AOuter>,
    buffer_: Option<AllocVec<T, AOuter>>,
}

impl<T, AOuter: Allocator> VecSink_<T, AOuter> {
    fn new_(alloc_: AOuter) -> Self {
        VecSink_ {
            alloc_: Some(alloc_),
            buffer_: None,
        }
    }
}

impl<T, AOuter: Allocator> SeqSink_<T> for VecSink_<T, AOuter> {
    type Output = AllocVec<T, AOuter>;

    fn begin_(&mut self, _count: Option<usize>) -> Result<(), TrMessageError> {
        let alloc = self.alloc_.take().ok_or(TrMessageError::UnexpectedToken)?;
        self.buffer_ = Some(AllocVec::new_in(alloc));
        Ok(())
    }

    fn push_(&mut self, value: T) -> Result<(), TrMessageError> {
        self.buffer_
            .as_mut()
            .ok_or(TrMessageError::UnexpectedToken)?
            .push(value);
        Ok(())
    }

    fn finish_(self) -> Result<Self::Output, TrMessageError> {
        self.buffer_.ok_or(TrMessageError::UnexpectedToken)
    }
}

impl<A, T, AOuter> TrEncode<AllocVec<T, AOuter>> for Vec<A>
where
    AOuter: Allocator,
    A: TrEncode<T>,
{
    fn encoder_with_ctx<'v, C>(
        value: &'v AllocVec<T, AOuter>,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = AllocVec<T, AOuter>>
    where
        C: TrEncodeCtx,
        AllocVec<T, AOuter>: 'v,
    {
        let config = ctx.message_config();
        let slice: &'v [T] = value.as_slice();
        let factory = |element: &'v T, config: MessageConfig| {
            <A as TrEncode<T>>::encoder_with_ctx(element, config)
        };
        SeqEncoder_::<AllocVec<T, AOuter>, T, _, _, _>::new_(
            value.len(),
            slice.iter(),
            config,
            factory,
        )
    }
}

impl<A, T, AOuter> TrDecode<AllocVec<T, AOuter>> for Vec<A>
where
    AOuter: Allocator,
    A: AdapterDecode<AOuter, T>,
{
    type Alloc = AOuter;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = AllocVec<T, AOuter>>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        let alloc = ctx.provider().alloc();
        let parent = ctx;
        let factory = move || {
            let child_ctx = <A as AdapterDecode<AOuter, T>>::decode_ctx(&parent);
            <A as TrDecode<T>>::decoder_with_ctx(child_ctx)
        };
        SeqDecoder_::new_(factory, VecSink_::<T, AOuter>::new_(alloc))
    }
}

impl<Outer: Allocator, A, T> AdapterDecode<Outer, AllocVec<T, Outer>> for Vec<A>
where
    A: AdapterDecode<Outer, T>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = C;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        // 同 allocator 策略：复用父上下文（动态预算随克隆保留）。
        parent.clone()
    }
}
