//! 内置叶子类型的消息层状态机与 [`TrEncode`] / [`TrDecode`] 实现。
//!
//! 本模块把 Rust 内置叶子类型到规范 [`TokenKind`] 的映射进入类型系统，使手写
//! 自定义 wire / 适配层的调用方可以直接通过 [`TrEncode`] / [`TrDecode`] 得到
//! 消息层 generator / parser，无需重复手写标量状态机：
//!
//! - 编码（[`TrEncode`]）：`u8..=u128`、`i8..=i128`、`f32`、`f64`、`bool`、
//!   `char`、`()`、`&str`、`&[u8]`、`alloc::string::String`、`Vec<u8, A>`，以及
//!   `str_alloc` feature 下的 `abs_str::String<A>`；
//! - 解码（[`TrDecode`]）：15 种原始标量（`Alloc = Global`）、
//!   `alloc::string::String`（`Alloc = Global`）、`Vec<u8, A>`（`Alloc = A`），
//!   以及 `str_alloc` feature 下的 `abs_str::String<A>`（`Alloc = A`）。
//!
//! 借用切片（`&'a str` / `&'a [u8]`）的解码依赖 arena 生命周期约束，不在本模块
//! 覆盖范围内；`Option<T>` 属于字段/容器 null 语义，也不在此实现。

use alloc::{alloc::Global, string::String as AllocString, vec::Vec};
use core::{alloc::Allocator, marker::PhantomData};

use super::{
    AllocProvider, DecodeAction, EncodeAck, EncodeAction, EncodeValue, TagWidth, TokenEvent,
    TokenKind, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx, TrMessageDecoder, TrMessageEncoder,
    TrMessageError, ValueRef,
};

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码状态机
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 发出单个 [`TokenKind`] / [`ValueRef`] 的叶子编码状态机。
///
/// `V` 标记逻辑源值类型（用于 `TrMessageEncoder::Value`），默认为载荷类型 `T`；
/// `String` / `abs_str::String<A>` / `Vec<u8, A>` 与 `&str` / `&[u8]` 共享
/// 同一借用载荷实现，同时各自携带精确的 `Value = Self`。
struct LeafEncoder_<T, V: ?Sized = T> {
    value_: T,
    done_: bool,
    marker_: PhantomData<fn() -> *const V>,
}

impl<T, V: ?Sized> LeafEncoder_<T, V> {
    /// 构造未完成的叶子编码器。
    const fn new_(value: T) -> Self {
        LeafEncoder_ {
            value_: value,
            done_: false,
            marker_: PhantomData,
        }
    }
}

/// 为可按值复制的标量生成 `TrMessageEncoder` 与 `TrEncode`。
macro_rules! impl_scalar_leaf_encode_ {
    ($(($ty:ty, $kind:ident, $val:ident)),* $(,)?) => {
        $(
            impl<'v> TrMessageEncoder<'v> for LeafEncoder_<$ty> {
                type Value = $ty;

                const TAG_WIDTH: TagWidth = TagWidth::U16;

                fn next(&mut self) -> EncodeAction<'v> {
                    if self.done_ {
                        EncodeAction::Done
                    } else {
                        EncodeAction::WriteValue {
                            kind: TokenKind::$kind,
                            value: EncodeValue::$val(self.value_),
                        }
                    }
                }

                fn ack(&mut self, ack: EncodeAck) {
                    if ack == EncodeAck::Value {
                        self.done_ = true;
                    }
                }
            }

            impl TrEncode for $ty {
                fn encoder_with_ctx<'v, C>(
                    value: &'v Self,
                    _ctx: C,
                ) -> impl TrMessageEncoder<'v, Value = Self>
                where
                    C: TrEncodeCtx,
                    Self: 'v,
                {
                    LeafEncoder_::<$ty>::new_(*value)
                }
            }
        )*
    };
}

impl_scalar_leaf_encode_!(
    (u8, U8, U8),
    (u16, U16, U16),
    (u32, U32, U32),
    (u64, U64, U64),
    (u128, U128, U128),
    (i8, I8, I8),
    (i16, I16, I16),
    (i32, I32, I32),
    (i64, I64, I64),
    (i128, I128, I128),
    (f32, F32, F32),
    (f64, F64, F64),
    (bool, Bool, Bool),
    (char, Char, Char),
);

impl<'v> TrMessageEncoder<'v> for LeafEncoder_<()> {
    type Value = ();

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.done_ {
            EncodeAction::Done
        } else {
            EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: EncodeValue::Null,
            }
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if ack == EncodeAck::Value {
            self.done_ = true;
        }
    }
}

impl TrEncode for () {
    fn encoder_with_ctx<'v, C>(value: &'v Self, _ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        let _ = value;
        LeafEncoder_::<()>::new_(())
    }
}

impl<'v, V: ?Sized> TrMessageEncoder<'v> for LeafEncoder_<&'v str, V> {
    type Value = V;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.done_ {
            EncodeAction::Done
        } else {
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::String(self.value_),
            }
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if ack == EncodeAck::Value {
            self.done_ = true;
        }
    }
}

impl<'a> TrEncode for &'a str {
    fn encoder_with_ctx<'v, C>(value: &'v Self, _ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        LeafEncoder_::<&'v str, &'a str>::new_(*value)
    }
}

impl TrEncode for AllocString {
    fn encoder_with_ctx<'v, C>(value: &'v Self, _ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        LeafEncoder_::<&'v str, AllocString>::new_(value.as_str())
    }
}

#[cfg(feature = "str_alloc")]
impl<A> TrEncode for abs_str::String<A>
where
    A: Allocator,
{
    fn encoder_with_ctx<'v, C>(value: &'v Self, _ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        LeafEncoder_::<&'v str, abs_str::String<A>>::new_(value.as_str())
    }
}

impl<'v, V: ?Sized> TrMessageEncoder<'v> for LeafEncoder_<&'v [u8], V> {
    type Value = V;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.done_ {
            EncodeAction::Done
        } else {
            EncodeAction::WriteValue {
                kind: TokenKind::Bytes,
                value: EncodeValue::Bytes(self.value_),
            }
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if ack == EncodeAck::Value {
            self.done_ = true;
        }
    }
}

impl<'a> TrEncode for &'a [u8] {
    fn encoder_with_ctx<'v, C>(value: &'v Self, _ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        LeafEncoder_::<&'v [u8], &'a [u8]>::new_(*value)
    }
}

impl<A> TrEncode for Vec<u8, A>
where
    A: Allocator,
{
    fn encoder_with_ctx<'v, C>(value: &'v Self, _ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        LeafEncoder_::<&'v [u8], Vec<u8, A>>::new_(value.as_slice())
    }
}

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码状态机
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 接收单个无 allocator 叶子值的解码状态机。
struct LeafDecoder_<T> {
    got_: Option<T>,
}

impl<T> LeafDecoder_<T> {
    /// 构造尚未收到值的叶子解码器。
    const fn new_() -> Self {
        LeafDecoder_ { got_: None }
    }
}

/// 为 14 种携带数值的原始标量生成 `TrMessageDecoder` 与 `TrDecode`。
macro_rules! impl_scalar_leaf_decode_ {
    ($(($ty:ty, $kind:ident, $val:ident)),* $(,)?) => {
        $(
            impl TrMessageDecoder for LeafDecoder_<$ty> {
                type Output = $ty;

                const TAG_WIDTH: TagWidth = TagWidth::U16;

                fn start(&self) -> DecodeAction {
                    DecodeAction::NeedValue {
                        kind: TokenKind::$kind,
                    }
                }

                fn on_event(
                    &mut self,
                    event: TokenEvent<'_>,
                ) -> Result<DecodeAction, TrMessageError> {
                    match event {
                        TokenEvent::Value {
                            kind: TokenKind::$kind,
                            value: ValueRef::$val(value),
                        } => {
                            self.got_ = Some(value);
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

            impl TrDecode for $ty {
                type Alloc = Global;

                fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = Self>
                where
                    C: TrDecodeCtx<Alloc = Self::Alloc>,
                {
                    LeafDecoder_::<$ty>::new_()
                }
            }
        )*
    };
}

impl_scalar_leaf_decode_!(
    (u8, U8, U8),
    (u16, U16, U16),
    (u32, U32, U32),
    (u64, U64, U64),
    (u128, U128, U128),
    (i8, I8, I8),
    (i16, I16, I16),
    (i32, I32, I32),
    (i64, I64, I64),
    (i128, I128, I128),
    (f32, F32, F32),
    (f64, F64, F64),
    (bool, Bool, Bool),
    (char, Char, Char),
);

impl TrMessageDecoder for LeafDecoder_<()> {
    type Output = ();

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::Unit,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            } => {
                self.got_ = Some(());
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

impl TrDecode for () {
    type Alloc = Global;

    fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        LeafDecoder_::<()>::new_()
    }
}

impl TrMessageDecoder for LeafDecoder_<AllocString> {
    type Output = AllocString;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::String,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } => {
                self.got_ = Some(AllocString::from(text));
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

impl TrDecode for AllocString {
    type Alloc = Global;

    fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        LeafDecoder_::<AllocString>::new_()
    }
}

/// 带 allocator provider 的字节串（`Vec<u8, A>`）解码状态机。
struct BytesLeafDecoder_<A: Allocator, P: AllocProvider<A>> {
    provider_: P,
    got_: Option<Vec<u8, A>>,
}

impl<A: Allocator, P: AllocProvider<A>> TrMessageDecoder for BytesLeafDecoder_<A, P> {
    type Output = Vec<u8, A>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::Bytes,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::Bytes,
                value: ValueRef::Bytes(bytes),
            } => {
                let mut out = Vec::with_capacity_in(bytes.len(), self.provider_.alloc());
                out.extend_from_slice(bytes);
                self.got_ = Some(out);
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

impl<A> TrDecode for Vec<u8, A>
where
    A: Allocator,
{
    type Alloc = A;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        BytesLeafDecoder_ {
            provider_: ctx.provider(),
            got_: None,
        }
    }
}

/// 带 allocator provider 的 `abs_str::String<A>` 解码状态机。
#[cfg(feature = "str_alloc")]
struct AbsStrLeafDecoder_<A: Allocator, P: AllocProvider<A>> {
    provider_: P,
    got_: Option<abs_str::String<A>>,
}

#[cfg(feature = "str_alloc")]
impl<A: Allocator, P: AllocProvider<A>> TrMessageDecoder for AbsStrLeafDecoder_<A, P> {
    type Output = abs_str::String<A>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::String,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } => {
                self.got_ = Some(abs_str::String::from_str_in(text, self.provider_.alloc()));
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

#[cfg(feature = "str_alloc")]
impl<A> TrDecode for abs_str::String<A>
where
    A: Allocator,
{
    type Alloc = A;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        AbsStrLeafDecoder_ {
            provider_: ctx.provider(),
            got_: None,
        }
    }
}

#[cfg(test)]
mod tests_ {
    use alloc::{alloc::Global, string::String as AllocString, vec, vec::Vec};

    use crate::message::{
        DecodeAction, DecodeCtx, DuplicatePolicy, EncodeAck, EncodeAction, EncodeValue,
        MessageConfig, OptionRepr, OrderPolicy, TokenEvent, TokenKind, TrDecode, TrEncode,
        TrEncodeExt, TrMessageDecoder, TrMessageEncoder, TrMessageError, UnknownPolicy, ValueRef,
    };

    /// 构造测试用消息配置。
    /// Build a message config for tests.
    fn config_() -> MessageConfig {
        MessageConfig {
            order: OrderPolicy::Any,
            unknown: UnknownPolicy::Error,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Absent,
        }
    }

    /// 驱动单个叶子编码器走完「写值 → ack → Done」全流程并断言发出的 `(kind, value)`。
    /// Drive a single leaf encoder through `WriteValue -> ack -> Done` and assert `(kind, value)`.
    fn assert_leaf_encode_<'e, T: TrEncode>(
        value: &T,
        expected_kind: TokenKind,
        expected: impl Into<EncodeValue<'e>>,
    ) {
        let expected: EncodeValue<'e> = expected.into();
        let mut generator = value.encoder_with_ctx(config_());
        assert_eq!(
            generator.next(),
            EncodeAction::WriteValue {
                kind: expected_kind,
                value: expected.clone(),
            }
        );
        // 未收到 ack 前重复调用 next 应保持幂等。
        assert_eq!(
            generator.next(),
            EncodeAction::WriteValue {
                kind: expected_kind,
                value: expected.clone(),
            }
        );
        generator.ack(EncodeAck::Value);
        assert_eq!(generator.next(), EncodeAction::Done);
    }

    /// 驱动单个叶子解码器完成「NeedValue → on_event → Done → finish」并断言产物。
    /// Drive a single leaf decoder through `NeedValue -> on_event -> Done -> finish` and assert output.
    fn decode_leaf_global_<T>(kind: TokenKind, value: ValueRef<'_>) -> T
    where
        T: TrDecode<Alloc = Global>,
    {
        let ctx = DecodeCtx::value(config_(), Global);
        let mut parser = T::decoder_with_ctx(ctx);
        assert_eq!(parser.start(), DecodeAction::NeedValue { kind });
        assert_eq!(
            parser.on_event(TokenEvent::Value { kind, value }),
            Ok(DecodeAction::Done)
        );
        match parser.finish() {
            Ok(out) => out,
            Err(_) => panic!("完成解码后 finish 应返回 Ok"),
        }
    }

    /// 测试全部 15 种原始标量的 `TrEncode` 动作序列。
    /// Test `TrEncode` action sequences for all 15 primitive scalars.
    ///
    /// - 目标 / Goal：每种原始标量都发出规范的 `TokenKind` 与 `ValueRef`，收到
    ///   `EncodeAck::Value` 后转入 `Done`。
    ///   / Every primitive scalar emits its canonical `TokenKind` and `ValueRef`,
    ///   then transitions to `Done` after `EncodeAck::Value`.
    /// - 手段 / Method：逐个调用 `TrEncode::encoder_with_ctx`，断言 `next` 与 `ack`。
    ///   / Invoke `TrEncode::encoder_with_ctx` on each scalar and assert `next` / `ack`.
    /// - 判定 / Criteria：15 种标量的 `(kind, value)` 与状态转移全部匹配预期。
    ///   / All 15 scalars emit the exact `(kind, value)` and reach `Done`.
    #[test]
    fn primitive_scalars_encode_actions_() {
        assert_leaf_encode_(&7u8, TokenKind::U8, ValueRef::U8(7));
        assert_leaf_encode_(&300u16, TokenKind::U16, ValueRef::U16(300));
        assert_leaf_encode_(&70_000u32, TokenKind::U32, ValueRef::U32(70_000));
        assert_leaf_encode_(&123_456_789u64, TokenKind::U64, ValueRef::U64(123_456_789));
        assert_leaf_encode_(&u128::MAX, TokenKind::U128, ValueRef::U128(u128::MAX));
        assert_leaf_encode_(&-7i8, TokenKind::I8, ValueRef::I8(-7));
        assert_leaf_encode_(&-300i16, TokenKind::I16, ValueRef::I16(-300));
        assert_leaf_encode_(&-70_000i32, TokenKind::I32, ValueRef::I32(-70_000));
        assert_leaf_encode_(
            &-123_456_789i64,
            TokenKind::I64,
            ValueRef::I64(-123_456_789),
        );
        assert_leaf_encode_(&i128::MIN, TokenKind::I128, ValueRef::I128(i128::MIN));
        assert_leaf_encode_(&1.5f32, TokenKind::F32, ValueRef::F32(1.5));
        assert_leaf_encode_(&-2.25f64, TokenKind::F64, ValueRef::F64(-2.25));
        assert_leaf_encode_(&true, TokenKind::Bool, ValueRef::Bool(true));
        assert_leaf_encode_(&'中', TokenKind::Char, ValueRef::Char('中'));
        assert_leaf_encode_(&(), TokenKind::Unit, ValueRef::Null);
    }

    /// 测试全部 15 种原始标量的 `TrDecode` 动作序列与类型错配报错。
    /// Test `TrDecode` action sequences and wrong-type rejection for all 15 primitive scalars.
    ///
    /// - 目标 / Goal：每种原始标量请求对应 `TokenKind`，接受匹配事件并返回原值；
    ///   收到错配事件时返回 `WrongType`，未完成时 `finish` 返回 `Err`。
    ///   / Every primitive scalar requests its `TokenKind`, yields the value on match,
    ///   returns `WrongType` on mismatch, and returns `Err` from `finish` before completion.
    /// - 手段 / Method：逐个构造 `decoder_with_ctx` 喂入匹配事件，并对 `u16` 额外测
    ///   未完成 `finish` 与错误事件。
    ///   / Feed matching events to each decoder and also test premature `finish` and
    ///   mismatched events on `u16`.
    /// - 判定 / Criteria：全部 15 种标量解码值与输入一致，异常路径返回预期错误。
    ///   / All 15 decoded values equal inputs, and error paths return expected errors.
    #[test]
    fn primitive_scalars_decode_actions_() {
        assert_eq!(
            decode_leaf_global_::<u8>(TokenKind::U8, ValueRef::U8(7)),
            7u8
        );
        assert_eq!(
            decode_leaf_global_::<u16>(TokenKind::U16, ValueRef::U16(300)),
            300u16
        );
        assert_eq!(
            decode_leaf_global_::<u32>(TokenKind::U32, ValueRef::U32(70_000)),
            70_000u32
        );
        assert_eq!(
            decode_leaf_global_::<u64>(TokenKind::U64, ValueRef::U64(123_456_789)),
            123_456_789u64
        );
        assert_eq!(
            decode_leaf_global_::<u128>(TokenKind::U128, ValueRef::U128(u128::MAX)),
            u128::MAX
        );
        assert_eq!(
            decode_leaf_global_::<i8>(TokenKind::I8, ValueRef::I8(-7)),
            -7i8
        );
        assert_eq!(
            decode_leaf_global_::<i16>(TokenKind::I16, ValueRef::I16(-300)),
            -300i16
        );
        assert_eq!(
            decode_leaf_global_::<i32>(TokenKind::I32, ValueRef::I32(-70_000)),
            -70_000i32
        );
        assert_eq!(
            decode_leaf_global_::<i64>(TokenKind::I64, ValueRef::I64(-123_456_789)),
            -123_456_789i64
        );
        assert_eq!(
            decode_leaf_global_::<i128>(TokenKind::I128, ValueRef::I128(i128::MIN)),
            i128::MIN
        );
        assert_eq!(
            decode_leaf_global_::<f32>(TokenKind::F32, ValueRef::F32(1.5)),
            1.5f32
        );
        assert_eq!(
            decode_leaf_global_::<f64>(TokenKind::F64, ValueRef::F64(-2.25)),
            -2.25f64
        );
        assert!(decode_leaf_global_::<bool>(
            TokenKind::Bool,
            ValueRef::Bool(true)
        ));
        assert_eq!(
            decode_leaf_global_::<char>(TokenKind::Char, ValueRef::Char('中')),
            '中'
        );
        decode_leaf_global_::<()>(TokenKind::Unit, ValueRef::Null);

        let ctx = DecodeCtx::value(config_(), Global);
        let mut parser = u16::decoder_with_ctx(ctx);
        assert_eq!(
            parser.on_event(TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String("bad"),
            }),
            Err(TrMessageError::WrongType)
        );
        assert!(parser.finish().is_err());
    }

    /// 测试字符串与字节串叶子（`&str` / `alloc::string::String` / `&[u8]` / `Vec<u8, A>`
    /// 及 `abs_str::String<A>`）的 `TrEncode` 与 `TrDecode`。
    /// Test `TrEncode` and `TrDecode` for string and byte-slice leaves (`&str`,
    /// `alloc::string::String`, `&[u8]`, `Vec<u8, A>`, and `abs_str::String<A>`).
    ///
    /// - 目标 / Goal：借用切片与 owned 字符串/字节串都映射到规范 `String`/`Bytes`
    ///   kind，allocator-aware 类型的解码通过 `DecodeCtx` 提供的 allocator 分配。
    ///   / Both borrowed slices and owned string/bytes map to canonical `String`/`Bytes`
    ///   kinds, and allocator-aware decoders allocate through `DecodeCtx`.
    /// - 手段 / Method：分别驱动 `&str`/`&[u8]`/`AllocString`/`Vec<u8, &Global>`（及
    ///   `str_alloc` 下的 `abs_str::String<&Global>`）的编解码动作。
    ///   / Drive encode/decode actions for `&str`, `&[u8]`, `AllocString`, `Vec<u8, &Global>`,
    ///   and `abs_str::String<&Global>` under `str_alloc`.
    /// - 判定 / Criteria：编码动作的借用内容与解码产物均与原始值相等。
    ///   / Encoded borrowed payloads and decoded outputs all equal the original values.
    #[test]
    fn string_and_bytes_leaves_encode_decode_() {
        let s: &str = "hello denco";
        assert_leaf_encode_(&s, TokenKind::String, ValueRef::String("hello denco"));

        let owned = AllocString::from("owned-str");
        assert_leaf_encode_(&owned, TokenKind::String, ValueRef::String("owned-str"));
        assert_eq!(
            decode_leaf_global_::<AllocString>(TokenKind::String, ValueRef::String("owned-str")),
            owned
        );

        let slice: &[u8] = &[0x01, 0x02, 0xff];
        assert_leaf_encode_(
            &slice,
            TokenKind::Bytes,
            ValueRef::Bytes(&[0x01, 0x02, 0xff]),
        );

        let bytes_vec: Vec<u8, Global> = vec![0xde, 0xad, 0xbe, 0xef];
        assert_leaf_encode_(
            &bytes_vec,
            TokenKind::Bytes,
            ValueRef::Bytes(&[0xde, 0xad, 0xbe, 0xef]),
        );

        let ref_ctx = DecodeCtx::value(config_(), &Global);
        let mut bytes_parser = Vec::<u8, &Global>::decoder_with_ctx(ref_ctx);
        assert_eq!(
            bytes_parser.start(),
            DecodeAction::NeedValue {
                kind: TokenKind::Bytes
            }
        );
        assert_eq!(
            bytes_parser.on_event(TokenEvent::Value {
                kind: TokenKind::Bytes,
                value: ValueRef::Bytes(&[1u8, 2u8, 3u8]),
            }),
            Ok(DecodeAction::Done)
        );
        let decoded_bytes = match bytes_parser.finish() {
            Ok(v) => v,
            Err(_) => panic!("Vec<u8, &Global> 解码应成功"),
        };
        assert_eq!(decoded_bytes.as_slice(), &[1u8, 2u8, 3u8]);

        #[cfg(feature = "str_alloc")]
        {
            let abs_s = abs_str::String::from_str_in("abs-str", &Global);
            assert_leaf_encode_(&abs_s, TokenKind::String, ValueRef::String("abs-str"));

            let str_ctx = DecodeCtx::value(config_(), &Global);
            let mut str_parser = abs_str::String::<&Global>::decoder_with_ctx(str_ctx);
            assert_eq!(
                str_parser.start(),
                DecodeAction::NeedValue {
                    kind: TokenKind::String
                }
            );
            assert_eq!(
                str_parser.on_event(TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String("abs-str"),
                }),
                Ok(DecodeAction::Done)
            );
            let decoded_str = match str_parser.finish() {
                Ok(v) => v,
                Err(_) => panic!("abs_str::String<&Global> 解码应成功"),
            };
            assert_eq!(decoded_str.as_str(), "abs-str");
        }
    }
}
