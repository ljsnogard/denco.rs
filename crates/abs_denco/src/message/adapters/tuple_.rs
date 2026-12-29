//! 元组 `(A, B)` / `(A, B, C)` / `(A, B, C, D)` 容器适配器。
//!
//! 适配器类型就是适配器元组本身，目标类型是对应数量的目标元组：例如
//! `(DisplayFromStr, Hex)` 适配 `(u16, Vec<u8>)`，
//! `#[denco(as = (DisplayFromStr, Hex))] pair: (u16, Vec<u8>)`。
//! 支持元数 2、3、4；每个位置独立使用对应适配器的子机。
//!
//! # 动作与事件
//!
//! - 编码：`WriteSeqBegin { count }` → 各位置子 generator 的动作 → `WriteSeqEnd`。
//!   编码经 owned 动作缓冲（[`collect_owned_actions_`]）重放：把每个位置子
//!   generator 依次驱动到 `Done` 后整体重放，便于统一处理异质子机类型。
//! - 解码：`NeedSeqBegin` → 逐位置 `NeedElemOrEnd { elem, allow_null: true }`；
//!   最后一个位置完成后返回 `NeedSeqEnd`，收到 `SeqEnd` 后完成。`SeqBegin { count:
//!   Some(c) }` 与元数不符或元素不足报 [`TrMessageError::CountMismatch`]。
//! - **allocator**：`TrDecode::Alloc` 取**首个位置**适配器的 `Alloc`（叶子元组为
//!   `Global`）。所有位置适配器都要满足 `AdapterDecode<首位置 Alloc, T>`：全叶子
//!   元组（Global）或全同 allocator 容器元组可用；混合「叶子 + 自定义 allocator
//!   容器」不在静态组合范围内（与 derive 的「≥2 个 allocator 类型参数不生成」限制
//!   一致）。
//! - `AdapterDecode<Outer, (T..)>` 的 `Ctx` 委托首个位置适配器的 `Ctx`；因此
//!   首个位置是叶子适配器时，任意父 allocator 都投影 Global 子上下文，而其余位置
//!   必须在 Global 下可用。
//! - `initial_value` 返回 `None`。
//!
//! # Examples
//!
//! ```
//! use abs_denco::adapters::{DisplayFromStr, Hex};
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
//! let value: (u16, Vec<u8>) = (7u16, vec![0x0au8]);
//! let mut generator =
//!     <(DisplayFromStr, Hex) as TrEncode<(u16, Vec<u8>)>>::encoder_with_ctx(&value, config);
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
//!         value: EncodeValue::OwnedString("0a".into()),
//!     }
//! );
//! generator.ack(EncodeAck::Value);
//! assert_eq!(generator.next(), EncodeAction::WriteSeqEnd);
//! generator.ack(EncodeAck::SeqEnd);
//! assert_eq!(generator.next(), EncodeAction::Done);
//! ```

use alloc::vec::Vec;
use core::alloc::Allocator;

use crate::message::{
    AdapterDecode, DecodeAction, EncodeAction, TagWidth, TokenEvent, TrDecode, TrDecodeCtx,
    TrEncode, TrEncodeCtx, TrMessageDecoder, TrMessageEncoder, TrMessageError,
};

use super::{
    owned_actions_::{OwnedActionsEncoder_, collect_owned_actions_},
    wire_::elem_or_end_request_,
};

/// 为元数 2..=4 的元组适配器生成编码 / 解码实现。
///
/// 每个元数一行：`(元数, 解码机名, (首位置适配器, 首位置目标, 首位置解码机泛型, 首位置
/// 期望 index 阶段, 首位置完成绑定名) => [(其余位置...), ...])`；其余位置的
/// 5 元组为 `(适配器, 目标, 解码机泛型, 元组下标 tokens, index 阶段, 完成绑定名)`。
macro_rules! tuple_adapter_impls_ {
    ($(
        (
            $arity:literal, $name:ident,
            ($fa:ident, $ft:ident, $fdec:ident, $fstage:literal, $fval:ident)
            => [ $(($a:ident, $t:ident, $dec:ident, $idx:tt, $stage:literal, $val:ident)),+ $(,)? ]
        )
    );+ $(;)?) => { $(
        /// 元组解码状态机：逐位置驱动元素子机并汇总输出。
        struct $name<$fdec, $($dec),+>
        where
            $fdec: TrMessageDecoder,
            $($dec: TrMessageDecoder,)+
        {
            children_: (Option<$fdec>, $(Option<$dec>,)+),
            slots_: (
                Option<<$fdec as TrMessageDecoder>::Output>,
                $(Option<<$dec as TrMessageDecoder>::Output>,)+
            ),
            got_: Option<(
                <$fdec as TrMessageDecoder>::Output,
                $(<$dec as TrMessageDecoder>::Output,)+
            )>,
            index_: usize,
            started_: bool,
        }

        impl<$fdec, $($dec),+> $name<$fdec, $($dec),+>
        where
            $fdec: TrMessageDecoder,
            $($dec: TrMessageDecoder,)+
        {
            /// 用已构造好的各位置子机初始化解码器。
            fn new_(children: ($fdec, $($dec,)+)) -> Self {
                $name {
                    children_: (Some(children.0), $(Some(children.$idx),)+),
                    // 各槽都是 `Option<T>`，元组 `Default` 为全 `None`。
                    slots_: Default::default(),
                    got_: None,
                    index_: 0usize,
                    started_: false,
                }
            }

            /// 为当前位置构造 `NeedElemOrEnd` 请求（位置由 `index_` 决定）。
            fn begin_next_(&mut self) -> Result<DecodeAction, TrMessageError> {
                self.started_ = false;
                let start_action = match self.index_ {
                    $fstage => self
                        .children_
                        .0
                        .as_ref()
                        .ok_or(TrMessageError::UnexpectedToken)?
                        .start(),
                    $($stage => self
                        .children_
                        .$idx
                        .as_ref()
                        .ok_or(TrMessageError::UnexpectedToken)?
                        .start(),)+
                    _ => return Err(TrMessageError::UnexpectedToken),
                };
                elem_or_end_request_(start_action)
            }

            /// 把事件转发给当前元素子机。
            fn feed_current_(
                &mut self,
                event: TokenEvent<'_>,
            ) -> Result<DecodeAction, TrMessageError> {
                match self.index_ {
                    $fstage => match self.children_.0.as_mut() {
                        Some(child) => child.on_event(event),
                        None => Err(TrMessageError::UnexpectedToken),
                    },
                    $($stage => match self.children_.$idx.as_mut() {
                        Some(child) => child.on_event(event),
                        None => Err(TrMessageError::UnexpectedToken),
                    },)+
                    _ => Err(TrMessageError::UnexpectedToken),
                }
            }

            /// 取走当前元素子机的输出并放入对应槽。
            fn finish_current_(&mut self) -> Result<(), TrMessageError> {
                match self.index_ {
                    $fstage => {
                        let child = self
                            .children_
                            .0
                            .take()
                            .ok_or(TrMessageError::UnexpectedToken)?;
                        let output = child
                            .finish()
                            .map_err(|_| TrMessageError::UnexpectedToken)?;
                        self.slots_.0 = Some(output);
                        Ok(())
                    }
                    $($stage => {
                        let child = self
                            .children_
                            .$idx
                            .take()
                            .ok_or(TrMessageError::UnexpectedToken)?;
                        let output = child
                            .finish()
                            .map_err(|_| TrMessageError::UnexpectedToken)?;
                        self.slots_.$idx = Some(output);
                        Ok(())
                    },)+
                    _ => Err(TrMessageError::UnexpectedToken),
                }
            }

            /// 把全部槽组装成目标元组；任一槽缺失报 `CountMismatch`。
            fn complete_(&mut self) -> Result<(), TrMessageError> {
                match (self.slots_.0.take(), $(self.slots_.$idx.take(),)+) {
                    (Some($fval), $(Some($val),)+) => {
                        self.got_ = Some(($fval, $($val,)+));
                        Ok(())
                    }
                    _ => Err(TrMessageError::CountMismatch),
                }
            }

            /// 当前是否已取走全部元素、正在等待 `SeqEnd`。
            fn waiting_end_(&self) -> bool {
                self.index_ == $arity + 1usize
            }
        }

        impl<$fdec, $($dec),+> TrMessageDecoder for $name<$fdec, $($dec),+>
        where
            $fdec: TrMessageDecoder,
            $($dec: TrMessageDecoder,)+
        {
            type Output = (
                <$fdec as TrMessageDecoder>::Output,
                $(<$dec as TrMessageDecoder>::Output,)+
            );

            const TAG_WIDTH: TagWidth = TagWidth::U16;

            fn start(&self) -> DecodeAction {
                if self.got_.is_some() {
                    DecodeAction::Done
                } else {
                    DecodeAction::NeedSeqBegin
                }
            }

            fn on_event(
                &mut self,
                event: TokenEvent<'_>,
            ) -> Result<DecodeAction, TrMessageError> {
                if self.index_ == 0usize {
                    let TokenEvent::SeqBegin { count } = event else {
                        return Err(TrMessageError::UnexpectedToken);
                    };
                    if let Some(count) = count
                        && count != $arity
                    {
                        return Err(TrMessageError::CountMismatch);
                    }
                    self.index_ = 1usize;
                    return self.begin_next_();
                }
                if self.waiting_end_() {
                    if matches!(event, TokenEvent::SeqEnd) && self.got_.is_some() {
                        return Ok(DecodeAction::Done);
                    }
                    return Err(TrMessageError::UnexpectedToken);
                }
                if self.got_.is_some() {
                    return Err(TrMessageError::UnexpectedToken);
                }
                if !self.started_ && matches!(event, TokenEvent::SeqEnd) {
                    // 元素尚未开始就收到外层 `SeqEnd`：固定元数元组缺元素。
                    return Err(TrMessageError::CountMismatch);
                }
                let action = self.feed_current_(event)?;
                self.started_ = true;
                if !matches!(action, DecodeAction::Done) {
                    return Ok(action);
                }
                self.finish_current_()?;
                self.index_ += 1usize;
                if self.waiting_end_() {
                    self.complete_()?;
                    return Ok(DecodeAction::NeedSeqEnd);
                }
                self.begin_next_()
            }

            fn finish(self) -> Result<Self::Output, Self> {
                match self.got_ {
                    Some(value) => Ok(value),
                    None => Err(self),
                }
            }
        }

        impl<$fa, $ft, $($a, $t),+> TrEncode<($ft, $($t,)+)> for ($fa, $($a,)+)
        where
            $fa: TrEncode<$ft>,
            $($a: TrEncode<$t>,)+
        {
            fn encoder_with_ctx<'v, C>(
                value: &'v ($ft, $($t,)+),
                ctx: C,
            ) -> impl TrMessageEncoder<'v, Value = ($ft, $($t,)+)>
            where
                C: TrEncodeCtx,
                ($ft, $($t,)+): 'v,
            {
                let config = ctx.message_config();
                let mut actions: Vec<EncodeAction<'static>> = Vec::new();
                actions.push(EncodeAction::WriteSeqBegin { count: $arity });
                actions.extend(collect_owned_actions_(
                    <$fa as TrEncode<$ft>>::encoder_with_ctx(&value.0, config),
                ));
                $(
                    actions.extend(collect_owned_actions_(
                        <$a as TrEncode<$t>>::encoder_with_ctx(&value.$idx, config),
                    ));
                )+
                actions.push(EncodeAction::WriteSeqEnd);
                OwnedActionsEncoder_::<'v, ($ft, $($t,)+)>::new_(actions)
            }
        }

        impl<$fa, $ft, $($a, $t),+> TrDecode<($ft, $($t,)+)> for ($fa, $($a,)+)
        where
            $fa: AdapterDecode<<$fa as TrDecode<$ft>>::Alloc, $ft>,
            $($a: AdapterDecode<<$fa as TrDecode<$ft>>::Alloc, $t>,)+
        {
            type Alloc = <$fa as TrDecode<$ft>>::Alloc;

            fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = ($ft, $($t,)+)>
            where
                C: TrDecodeCtx<Alloc = Self::Alloc>,
            {
                let children = (
                    <$fa as TrDecode<$ft>>::decoder_with_ctx(
                        <$fa as AdapterDecode<<$fa as TrDecode<$ft>>::Alloc, $ft>>::decode_ctx(
                            &ctx,
                        ),
                    ),
                    $(<$a as TrDecode<$t>>::decoder_with_ctx(
                        <$a as AdapterDecode<<$fa as TrDecode<$ft>>::Alloc, $t>>::decode_ctx(
                            &ctx,
                        ),
                    ),)+
                );
                $name::new_(children)
            }
        }

        impl<Outer: Allocator, $fa, $ft, $($a, $t),+> AdapterDecode<Outer, ($ft, $($t,)+)>
            for ($fa, $($a,)+)
        where
            $fa: AdapterDecode<Outer, $ft>,
            $fa: AdapterDecode<<$fa as TrDecode<$ft>>::Alloc, $ft>,
            $($a: AdapterDecode<<$fa as TrDecode<$ft>>::Alloc, $t>,)+
        {
            type Ctx<C: TrDecodeCtx<Alloc = Outer>> =
                <$fa as AdapterDecode<Outer, $ft>>::Ctx<C>;

            fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
                <$fa as AdapterDecode<Outer, $ft>>::decode_ctx(parent)
            }
        }
    )+ };
}

tuple_adapter_impls_! {
    (
        2usize, TupleDecoder2_,
        (A0, T0, D0, 1usize, v0)
        => [(A1, T1, D1, 1, 2usize, v1)]
    );
    (
        3usize, TupleDecoder3_,
        (A0, T0, D0, 1usize, v0)
        => [
            (A1, T1, D1, 1, 2usize, v1),
            (A2, T2, D2, 2, 3usize, v2),
        ]
    );
    (
        4usize, TupleDecoder4_,
        (A0, T0, D0, 1usize, v0)
        => [
            (A1, T1, D1, 1, 2usize, v1),
            (A2, T2, D2, 2, 3usize, v2),
            (A3, T3, D3, 3, 4usize, v3),
        ]
    );
}
