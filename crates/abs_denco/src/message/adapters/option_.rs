//! `Option<A>` 容器适配器：为 `Option<T>` 提供「或显式 null」语义。
//!
//! 适配器直接复用 core 的 [`Option`] 作为类型（`abs_denco::adapters::Option` 是
//! core 类型的 re-export），用户写 `#[denco(as = Option<DisplayFromStr>)]` 即可。
//! 元素 / 值的 codec 由内层适配器 `A` 提供。
//!
//! # 编码
//!
//! - `None` 一律写显式 null：单个 `WriteValue { kind: TokenKind::Unit, value:
//!   EncodeValue::Null }` 动作（不读取 `OptionRepr`，也不省略字段）。
//! - `Some(value)` 直接委托 `A` 的 generator（逐动作转发，不缓冲）。
//!
//! 字段位置「`OptionRepr::Absent` 时省略字段」由父机（derive / 字段机器）根据
//! 字段声明类型是否为 `Option<...>` 与值是否为 `None` 决定；适配器只负责值本身，
//! 不拥有 presence 开关。父机选择省略时不会调用本适配器。
//!
//! # 解码
//!
//! - 起始动作是子机 `start()` 的「或显式 null」版本：容器型起始动作（`Struct` /
//!   `Seq` / `Map` / `Enum`，含 `...OrNull`）经 [`DecodeAction::or_null`] 映射为
//!   `...OrNull` 析取；`NeedValueOneOf` 额外并入 [`TokenKindMask::UNIT`] 候选，
//!   使显式 null 也能作为 `Value { kind: Unit, value: Null }` 到达；叶子起始动作
//!   保持原样（leaf null 事件形态由 token 层按 `OptionRepr` 产生）。
//! - 起始阶段收到 `TokenEvent::Null`（容器型）或 `TokenEvent::Value { value:
//!   ValueRef::Null, .. }`（叶子 / `ValueOneOf`）→ 产出 `Some(None)` 并 `Done`。
//! - 否则把事件转发给 `A` 的子机；子机 `Done` 后 `finish` 得到 `T`，产出
//!   `Some(Some(T))`。
//! - 注意 `Option<()>`：`()` 的 wire 表示本身就是 null，`None` 与 `Some(())` 在
//!   线上不可区分；本适配器把 null 解释为 `None`。
//!
//! # 缺省值
//!
//! `initial_value` 恒为 `Some(None)`：字段缺失时自动成为 `None`（与 issue #28 的
//! deser 风格语义一致）。显式 null 由本适配器处理，不触发 `initial_value`。
//!
//! # allocator 与子上下文
//!
//! `TrDecode::Alloc = A::Alloc`；`AdapterDecode<Outer, Option<T>>` 的 `Ctx` 完全
//! 委托 `A` 的 `Ctx`（叶子 `A` 投影 Global，容器 `A` 同 allocator），并继承父
//! 动态预算。

use core::{alloc::Allocator, marker::PhantomData};

use crate::message::{
    AdapterDecode, DecodeAction, EncodeAck, EncodeAction, EncodeValue, TagWidth, TokenEvent,
    TokenKind, TokenKindMask, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx, TrMessageDecoder,
    TrMessageEncoder, TrMessageError, ValueRef,
};

/// `Option<A>` 适配器的编码 generator：`None` 写显式 null，`Some` 委托子机。
struct OptionEncoder_<'v, T, D> {
    child_: Option<D>,
    null_done_: bool,
    marker_: PhantomData<&'v T>,
}

impl<'v, T, D> TrMessageEncoder<'v> for OptionEncoder_<'v, T, D>
where
    T: 'v,
    D: TrMessageEncoder<'v, Value = T>,
{
    type Value = Option<T>;

    const TAG_WIDTH: TagWidth = D::TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.child_.as_mut() {
            Some(child) => child.next(),
            None if self.null_done_ => EncodeAction::Done,
            None => EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: EncodeValue::Null,
            },
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match self.child_.as_mut() {
            Some(child) => child.ack(ack),
            None => {
                if ack == EncodeAck::Value {
                    self.null_done_ = true;
                }
            }
        }
    }
}

impl<A, T> TrEncode<Option<T>> for Option<A>
where
    A: TrEncode<T>,
{
    fn encoder_with_ctx<'v, C>(
        value: &'v Option<T>,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = Option<T>>
    where
        C: TrEncodeCtx,
        Option<T>: 'v,
    {
        match value {
            None => OptionEncoder_ {
                child_: None,
                null_done_: false,
                marker_: PhantomData,
            },
            Some(inner) => OptionEncoder_ {
                child_: Some(<A as TrEncode<T>>::encoder_with_ctx(inner, ctx)),
                null_done_: false,
                marker_: PhantomData,
            },
        }
    }
}

/// 把子机起始动作转换为 `Option` 的「或显式 null」起始动作。
fn option_start_(raw: DecodeAction) -> DecodeAction {
    match raw {
        DecodeAction::NeedValueOneOf { kinds } => DecodeAction::NeedValueOneOf {
            kinds: kinds.union(TokenKindMask::UNIT),
        },
        other => other.or_null(),
    }
}

/// 判断事件是否表示起始位置的显式 null（按起始动作的形态分流事件种类）。
fn null_event_matches_(start_action: DecodeAction, event: &TokenEvent<'_>) -> bool {
    match start_action {
        DecodeAction::NeedStructBegin { .. }
        | DecodeAction::NeedStructBeginOrNull { .. }
        | DecodeAction::NeedSeqBegin
        | DecodeAction::NeedSeqBeginOrNull
        | DecodeAction::NeedMapBegin
        | DecodeAction::NeedMapBeginOrNull
        | DecodeAction::NeedEnumHead
        | DecodeAction::NeedEnumHeadOrNull => matches!(event, TokenEvent::Null),
        _ => matches!(
            event,
            TokenEvent::Value {
                value: ValueRef::Null,
                ..
            }
        ),
    }
}

/// `Option<A>` 的解码状态机：起始位置消费 null 或委托子机。
struct OptionDecoder_<T, D> {
    child_: Option<D>,
    start_action_: DecodeAction,
    started_: bool,
    got_: Option<Option<T>>,
}

impl<T, D> OptionDecoder_<T, D>
where
    D: TrMessageDecoder<Output = T>,
{
    fn new_(child: D) -> Self {
        let start_action_ = option_start_(child.start());
        OptionDecoder_ {
            child_: Some(child),
            start_action_,
            started_: false,
            got_: None,
        }
    }
}

impl<T, D> TrMessageDecoder for OptionDecoder_<T, D>
where
    D: TrMessageDecoder<Output = T>,
{
    type Output = Option<T>;

    const TAG_WIDTH: TagWidth = D::TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        if self.got_.is_some() {
            return DecodeAction::Done;
        }
        self.start_action_
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.got_.is_some() {
            return Err(TrMessageError::UnexpectedToken);
        }
        if !self.started_ {
            if null_event_matches_(self.start_action_, &event) {
                self.child_ = None;
                self.got_ = Some(None);
                return Ok(DecodeAction::Done);
            }
            self.started_ = true;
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
        self.got_ = Some(Some(value));
        Ok(DecodeAction::Done)
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

impl<A, T> TrDecode<Option<T>> for Option<A>
where
    A: TrDecode<T> + AdapterDecode<<A as TrDecode<T>>::Alloc, T>,
{
    type Alloc = <A as TrDecode<T>>::Alloc;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = Option<T>>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        let child_ctx = <A as AdapterDecode<Self::Alloc, T>>::decode_ctx(&ctx);
        let child = <A as TrDecode<T>>::decoder_with_ctx(child_ctx);
        OptionDecoder_::new_(child)
    }

    fn initial_value<C>(_ctx: &C) -> Option<Option<T>>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        Some(None)
    }
}

impl<Outer: Allocator, A, T> AdapterDecode<Outer, Option<T>> for Option<A>
where
    A: AdapterDecode<Outer, T>,
    A: AdapterDecode<<A as TrDecode<T>>::Alloc, T>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = <A as AdapterDecode<Outer, T>>::Ctx<C>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        <A as AdapterDecode<Outer, T>>::decode_ctx(parent)
    }
}
