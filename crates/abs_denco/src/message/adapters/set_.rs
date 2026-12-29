//! `BTreeSet<A>` 容器适配器（直接为 core `BTreeSet<A>` 实现）。
//!
//! 适配器复用 core 的 [`BTreeSet`] 作为类型（`abs_denco::adapters::BTreeSet` 是
//! core 类型的 re-export），目标类型是默认 allocator 的 `BTreeSet<T>`。元素经
//! 适配器 `A` 解码 / 编码。
//!
//! # 目标类型与 allocator 限制
//!
//! `BTreeSet<T, A>` 的 allocator 参数依赖 nightly `allocator_ext` +
//! `btreemap_alloc`（当前 crate 未启用，`cargo +stable build` 门禁要求保持关闭），
//! 因此本适配器只支持默认 `Global` 容器：`TrDecode::Alloc = Global`；
//! `AdapterDecode<Outer, BTreeSet<T>>` 对任意父 allocator 都投影
//! `DecodeCtx<Global, DefaultProvider>` 并继承父动态预算；元素适配器要求
//! `A: AdapterDecode<Global, T>`，`T: Ord`。
//!
//! # 动作与事件
//!
//! - 编码：按 `BTreeSet` 有序迭代发出 `WriteSeqBegin { count }` → 每个元素用 `A`
//!   的子 generator → `WriteSeqEnd`。
//! - 解码：`NeedSeqBegin` → 反复 `NeedElemOrEnd { elem, allow_null: true }` →
//!   `SeqEnd`；元素随解码插入集合。重复元素由 `BTreeSet::insert` 去重（不报
//!   `DuplicateField`，与 derive 的集合容器语义一致）。
//! - `initial_value` 返回 `None`（缺少集合字段不自动补空集合）。
//!
//! # Examples
//!
//! ```
//! use abs_denco::adapters::{BTreeSet, Hex};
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
//! let mut set: BTreeSet<Vec<u8>> = BTreeSet::new();
//! set.insert(vec![0x0au8]);
//! let mut generator =
//!     <BTreeSet<Hex> as TrEncode<BTreeSet<Vec<u8>>>>::encoder_with_ctx(&set, config);
//! assert_eq!(generator.next(), EncodeAction::WriteSeqBegin { count: 1 });
//! generator.ack(EncodeAck::SeqBegin);
//! assert_eq!(
//!     generator.next(),
//!     EncodeAction::WriteValue {
//!         kind: TokenKind::String,
//!         value: EncodeValue::OwnedString("0a".into()),
//!     }
//! );
//! generator.ack(EncodeAck::Value);
//! assert_eq!(generator.next(), EncodeAction::WriteSeqEnd);
//! generator.ack(EncodeAck::SeqEnd);
//! assert_eq!(generator.next(), EncodeAction::Done);
//! ```

use alloc::collections::BTreeSet;
use core::alloc::Allocator;

use crate::allocator::Global;
use crate::message::{
    AdapterDecode, DecodeCtx, DefaultProvider, MessageConfig, TrDecode, TrDecodeCtx, TrEncode,
    TrEncodeCtx, TrMessageDecoder, TrMessageEncoder, TrMessageError,
};

use super::seq_::{SeqDecoder_, SeqEncoder_, SeqSink_};

/// `BTreeSet<T>` 的集合解码缓冲 sink（重复元素静默去重）。
struct SetSink_<T: Ord> {
    buffer_: Option<BTreeSet<T>>,
}

impl<T: Ord> SetSink_<T> {
    fn new_() -> Self {
        SetSink_ { buffer_: None }
    }
}

impl<T: Ord> SeqSink_<T> for SetSink_<T> {
    type Output = BTreeSet<T>;

    fn begin_(&mut self, _count: Option<usize>) -> Result<(), TrMessageError> {
        self.buffer_ = Some(BTreeSet::new());
        Ok(())
    }

    fn push_(&mut self, value: T) -> Result<(), TrMessageError> {
        let buffer = self
            .buffer_
            .as_mut()
            .ok_or(TrMessageError::UnexpectedToken)?;
        buffer.insert(value);
        Ok(())
    }

    fn finish_(self) -> Result<Self::Output, TrMessageError> {
        self.buffer_.ok_or(TrMessageError::UnexpectedToken)
    }
}

impl<A, T> TrEncode<BTreeSet<T>> for BTreeSet<A>
where
    A: TrEncode<T>,
{
    fn encoder_with_ctx<'v, C>(
        value: &'v BTreeSet<T>,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = BTreeSet<T>>
    where
        C: TrEncodeCtx,
        BTreeSet<T>: 'v,
    {
        let config = ctx.message_config();
        let factory = |element: &'v T, config: MessageConfig| {
            <A as TrEncode<T>>::encoder_with_ctx(element, config)
        };
        SeqEncoder_::<BTreeSet<T>, T, _, _, _>::new_(value.len(), value.iter(), config, factory)
    }
}

impl<A, T> TrDecode<BTreeSet<T>> for BTreeSet<A>
where
    T: Ord,
    A: AdapterDecode<Global, T>,
{
    type Alloc = Global;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = BTreeSet<T>>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        let parent = ctx;
        let factory = move || {
            let child_ctx = <A as AdapterDecode<Global, T>>::decode_ctx(&parent);
            <A as TrDecode<T>>::decoder_with_ctx(child_ctx)
        };
        SeqDecoder_::new_(factory, SetSink_::<T>::new_())
    }
}

impl<Outer: Allocator, A, T> AdapterDecode<Outer, BTreeSet<T>> for BTreeSet<A>
where
    T: Ord,
    A: AdapterDecode<Global, T>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        // 继承父上下文的动态/回溯预算。
        DecodeCtx::default_alloc(parent.message_config())
            .with_dynamic_budget(parent.dynamic_budget())
    }
}
