//! 用户类型 codec 入口 trait：把「构造 parser / generator」从 inherent 方法
//! 提升为可约束的用户类型 trait。
//!
//! # 与机器 trait 的分工
//!
//! [`TrMessageDecoder`] / [`TrMessageEncoder`] 是**机器 trait**，由 derive 生成的
//! 私有 parser / generator 实现；本模块的 [`TrDecode`] / [`TrEncode`] 是**用户类型
//! 与适配器的 trait**，只负责构造机器：
//!
//! - [`TrDecode::decoder_with_ctx`] 构造一个 `Output = T` 的
//!   [`TrMessageDecoder`]；`TrDecode<T>` 的 `T` 默认为 `Self`，数据类型的自身实现
//!   写作 `impl TrDecode for Foo`，适配器写作 `impl TrDecode<Target> for Adapter`；
//! - [`TrEncode::encoder_with_ctx`] 构造一个借用 `&T` 的 [`TrMessageEncoder`]；
//!   同样以 `T = Self` 为默认目标（适配器写 `impl TrEncode<Target> for Adapter`）。
//!
//! format crate 的 wrapper（`MpDecoder` / `JsonDecoder` 等）仍然接收机器 trait
//! 对象，因此本模块不改变既有入口、wire 或状态机。
//!
//! # 上下文与 allocator 策略
//!
//! - [`TrEncodeCtx`] 只提供 [`MessageConfig`]，按值返回（配置是 `Copy`），避免
//!   generator 的 opaque 类型捕获 ctx 借用；
//! - [`TrDecodeCtx`] 提供 [`MessageConfig`]、allocator provider 与动态预算；
//!   `TrDecodeCtx: Clone`，容器/回溯适配器需要重建子机。
//! - 适配器在字段/容器位置可能需要**与父上下文不同的 allocator**（叶子适配器用
//!   `Global`，容器适配器沿用父 allocator）。该投影由 [`AdapterDecode`] 显式
//!   表达：`decode_ctx(&parent)` 从父上下文构造适配器 `TrDecode::Alloc` 对应的
//!   子上下文；derive 生成物统一经它构造适配器子机。
//!
//! # 缺省值
//!
//! [`TrDecode::initial_value`]（deser 风格）表示「字段缺失时可使用的初值」：
//! `Some(v)` 允许字段缺失并填 `v`；`None` 表示没有缺省值。字段缺失时优先级为
//! `#[denco(default)]` > `initial_value` > 缺失错误；显式 null 仍由 codec 处理。
//!
//! # Examples
//!
//! ```
//! use abs_denco::message::{AllocProvider, DecodeCtx, MessageConfig, OptionRepr,
//!     OrderPolicy, TrDecodeCtx, UnknownPolicy, DuplicatePolicy};
//! use std::alloc::Global;
//!
//! let config = MessageConfig {
//!     order: OrderPolicy::Any,
//!     unknown: UnknownPolicy::Error,
//!     duplicate: DuplicatePolicy::Error,
//!     option_repr: OptionRepr::Absent,
//! };
//! let ctx = DecodeCtx::value(config, Global);
//! assert_eq!(ctx.message_config(), config);
//! let _: Global = ctx.provider().alloc();
//! ```

use core::{alloc::Allocator, marker::PhantomData};

use super::{
    __alloc::{AllocProvider, DefaultProvider, ValueProvider},
    DynamicBudget, EncodeValue, MessageConfig, TokenKind, TokenKindMask, TrMessageDecoder,
    TrMessageEncoder,
};

/// 编码方向的用户类型上下文。
///
/// 只承载构造 generator 所需的 [`MessageConfig`]；allocator 不参与编码（generator
/// 只借出 `&'v T`，需要 owned 临时表示时走 [`EncodeValue`] 的 owned 变体）。
/// `message_config` 按值返回，调用方应传入 owned 配置或实现了本 trait 的 owned
/// 上下文；不要实现成 `&MessageConfig`，否则 generator 的 opaque 类型会捕获该借用。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{MessageConfig, OptionRepr, OrderPolicy,
///     TrEncodeCtx, UnknownPolicy, DuplicatePolicy};
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// assert_eq!(config.message_config(), config);
/// ```
pub trait TrEncodeCtx {
    /// 返回构造 generator 使用的复合层消息配置。
    fn message_config(&self) -> MessageConfig;
}

impl TrEncodeCtx for MessageConfig {
    fn message_config(&self) -> MessageConfig {
        *self
    }
}

/// 编码入口（目标类型参数化；`T = Self` 为默认目标）。
///
/// derive 为每个 `#[derive(Encode)]` 类型实现 `impl TrEncode for Foo`；本 crate
/// 也为内置叶子类型（`u8..=u128`、`i8..=i128`、`f32`/`f64`、`bool`、`char`、
/// `()`、`&str`、`&[u8]`、`alloc::string::String`、`Vec<u8, A>` 及 `str_alloc`
/// 下的 `abs_str::String<A>`）提供对应规范 [`TokenKind`] 的内置实现。
///
/// 适配器为**别的目标类型**提供 codec，写作 `impl TrEncode<Target> for Adapter`
/// （例如 `impl TrEncode<Port> for PortAsU32`）。
///
/// 需要 `value.encoder_with_ctx(config)` 方法调用语法时，引入 [`TrEncodeExt`]。
///
/// # Examples
///
/// ```
/// # use abs_denco::message::{MessageConfig, OptionRepr, OrderPolicy,
/// #     TrEncode, TrEncodeCtx, UnknownPolicy, DuplicatePolicy};
/// # use abs_denco::message::{TrMessageEncoder, EncodeAction, TagWidth};
/// # struct Value;
/// # impl TrEncode for Value {
/// #     fn encoder_with_ctx<'v, C>(_value: &'v Self, ctx: C)
/// #         -> impl TrMessageEncoder<'v, Value = Self>
/// #     where
/// #         C: TrEncodeCtx,
/// #         Self: 'v,
/// #     {
/// #         let _ = ctx.message_config();
/// #         Done
/// #     }
/// # }
/// # struct Done;
/// # impl<'v> TrMessageEncoder<'v> for Done {
/// #     type Value = Value;
/// #     const TAG_WIDTH: TagWidth = TagWidth::U16;
/// #     fn next(&mut self) -> EncodeAction<'v> { EncodeAction::Done }
/// #     fn ack(&mut self, _ack: abs_denco::message::EncodeAck) {}
/// # }
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let _ = <Value as TrEncode<Value>>::encoder_with_ctx(&Value, config);
/// ```
pub trait TrEncode<T: ?Sized = Self> {
    /// 用 `ctx` 构造借用 `value` 的格式无关 generator（其 `Value = T`）。
    fn encoder_with_ctx<'v, C>(value: &'v T, ctx: C) -> impl TrMessageEncoder<'v, Value = T>
    where
        C: TrEncodeCtx,
        T: 'v;
}

/// [`TrEncode`] 的便捷扩展层：让自身实现的类型仍可写 `value.encoder_with_ctx(ctx)`。
///
/// 仅对 `T: TrEncode<T>`（自身实现）提供方法；适配器请使用 UFCS
/// `<Adapter as TrEncode<Target>>::encoder_with_ctx(value, ctx)`。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{MessageConfig, TrEncodeExt};
/// use abs_denco::message::{DuplicatePolicy, OptionRepr, OrderPolicy, UnknownPolicy};
///
/// let value = 7u16;
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let _generator = value.encoder_with_ctx(config);
/// ```
pub trait TrEncodeExt: TrEncode<Self> + Sized {
    /// 见 [`TrEncode::encoder_with_ctx`]。
    fn encoder_with_ctx<'v, C>(&'v self, ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        <Self as TrEncode<Self>>::encoder_with_ctx(self, ctx)
    }
}

impl<T: TrEncode<T>> TrEncodeExt for T {}

/// 解码方向的 allocator 提供者上下文。
///
/// `Provider` 决定 1 个 allocator 参数从哪来：`DefaultProvider` 覆盖
/// `A: Allocator + Default`，`ValueProvider<A>` 覆盖 `A: Allocator + Clone`。
/// 0 个 allocator 参数的类型仍要求一个 `Alloc = Global` 的 provider 来满足统一
/// 签名，但 parser 不会读取它。
///
/// 本 trait 以 [`Clone`] 为 supertrait：容器/回溯适配器需要重建子 decoder。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{DecodeCtx, MessageConfig, OptionRepr, OrderPolicy,
///     TrDecodeCtx, UnknownPolicy, DuplicatePolicy};
/// use std::alloc::Global;
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let ctx = DecodeCtx::value(config, Global);
/// assert_eq!(ctx.message_config(), config);
/// ```
pub trait TrDecodeCtx: Clone {
    /// 解码输出中 allocator 类型参数对应的 allocator 类型。
    type Alloc: Allocator;

    /// 产出一个 allocator 值的 provider。
    type Provider: AllocProvider<Self::Alloc> + Clone;

    /// 返回构造 parser 使用的复合层消息配置。
    fn message_config(&self) -> MessageConfig;

    /// 返回 allocator provider；parser 在构造时克隆它并保存。
    fn provider(&self) -> Self::Provider;

    /// 返回动态/回溯通道的缓冲预算。
    ///
    /// 默认返回 [`DynamicBudget::default`]（1 MiB）；只有使用回溯适配器或
    /// `Recording` 时才生效，typed 路径不读取。
    fn dynamic_budget(&self) -> DynamicBudget {
        DynamicBudget::default()
    }
}

/// [`TrDecodeCtx`] 的标准实现：持有消息配置、allocator provider 与动态预算。
///
/// 0 个 allocator 参数的类型使用 [`Global`](crate::allocator::Global)；
/// 1 个 allocator 参数的类型按 allocator 的能力选择构造器：
///
/// - [`DecodeCtx::value`]：`A: Allocator + Clone`，典型是 `&'a Arena` 或 `Global`；
/// - [`DecodeCtx::default_alloc`]：`A: Allocator + Default`，典型是 owned bump
///   allocator（不要求 `Clone`）。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{DecodeCtx, MessageConfig, OptionRepr, OrderPolicy,
///     TrDecodeCtx, UnknownPolicy, DuplicatePolicy, DynamicBudget};
/// use std::alloc::Global;
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let value_ctx = DecodeCtx::value(config, Global);
/// assert_eq!(value_ctx.message_config(), config);
///
/// let default_ctx = DecodeCtx::<Global, _>::default_alloc(config);
/// assert_eq!(default_ctx.message_config(), config);
///
/// let small = DecodeCtx::value(config, Global)
///     .with_dynamic_budget(DynamicBudget::new(64usize));
/// assert_eq!(small.dynamic_budget().max_buffer_bytes, 64usize);
/// ```
pub struct DecodeCtx<A: Allocator, P: AllocProvider<A> + Clone> {
    config_: MessageConfig,
    provider_: P,
    budget_: DynamicBudget,
    alloc_marker_: PhantomData<A>,
}

impl<A: Allocator, P: AllocProvider<A> + Clone> Clone for DecodeCtx<A, P> {
    fn clone(&self) -> Self {
        DecodeCtx {
            config_: self.config_,
            provider_: self.provider_.clone(),
            budget_: self.budget_,
            alloc_marker_: PhantomData,
        }
    }
}

impl<A: Allocator, P: AllocProvider<A> + Clone> DecodeCtx<A, P> {
    /// 用消息配置与任意 allocator provider 构造上下文。
    pub fn new(config: MessageConfig, provider: P) -> Self {
        DecodeCtx {
            config_: config,
            provider_: provider,
            budget_: DynamicBudget::default(),
            alloc_marker_: PhantomData,
        }
    }

    /// 设置动态/回溯通道的缓冲预算。
    pub fn with_dynamic_budget(mut self, budget: DynamicBudget) -> Self {
        self.budget_ = budget;
        self
    }

    /// 返回构造 parser 使用的复合层消息配置。
    ///
    /// 与 [`TrEncodeCtx::message_config`] / [`TrDecodeCtx::message_config`] 同值；
    /// 因为 `DecodeCtx` 同时实现两个 trait，提供 inherent 方法避免方法名歧义。
    pub fn message_config(&self) -> MessageConfig {
        self.config_
    }

    /// 返回 allocator provider 的副本。
    pub fn provider(&self) -> P {
        self.provider_.clone()
    }

    /// 返回动态/回溯通道的缓冲预算。
    pub fn dynamic_budget(&self) -> DynamicBudget {
        self.budget_
    }
}

impl<A: Allocator + Clone> DecodeCtx<A, ValueProvider<A>> {
    /// 用显式 allocator 值构造上下文；parser 每次分配时克隆它。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{DecodeCtx, MessageConfig, OptionRepr, OrderPolicy,
    ///     TrDecodeCtx, UnknownPolicy, DuplicatePolicy};
    /// use std::alloc::Global;
    ///
    /// let config = MessageConfig {
    ///     order: OrderPolicy::Any,
    ///     unknown: UnknownPolicy::Error,
    ///     duplicate: DuplicatePolicy::Error,
    ///     option_repr: OptionRepr::Absent,
    /// };
    /// let ctx = DecodeCtx::value(config, Global);
    /// let _ = ctx.provider();
    /// ```
    pub fn value(config: MessageConfig, alloc: A) -> Self {
        Self::new(config, ValueProvider(alloc))
    }
}

impl<A: Allocator + Default> DecodeCtx<A, DefaultProvider> {
    /// 用 `A::default()` 作为 allocator 来源构造上下文。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{DecodeCtx, MessageConfig, OptionRepr, OrderPolicy,
    ///     TrDecodeCtx, UnknownPolicy, DuplicatePolicy};
    /// use std::alloc::Global;
    ///
    /// let config = MessageConfig {
    ///     order: OrderPolicy::Any,
    ///     unknown: UnknownPolicy::Error,
    ///     duplicate: DuplicatePolicy::Error,
    ///     option_repr: OptionRepr::Absent,
    /// };
    /// let ctx = DecodeCtx::<Global, _>::default_alloc(config);
    /// let _ = ctx.provider();
    /// ```
    pub fn default_alloc(config: MessageConfig) -> Self {
        Self::new(config, DefaultProvider)
    }
}

impl<A: Allocator, P: AllocProvider<A> + Clone> TrDecodeCtx for DecodeCtx<A, P> {
    type Alloc = A;
    type Provider = P;

    fn message_config(&self) -> MessageConfig {
        self.config_
    }

    fn provider(&self) -> Self::Provider {
        self.provider_.clone()
    }

    fn dynamic_budget(&self) -> DynamicBudget {
        self.budget_
    }
}

impl<A: Allocator, P: AllocProvider<A> + Clone> TrEncodeCtx for DecodeCtx<A, P> {
    fn message_config(&self) -> MessageConfig {
        self.config_
    }
}

/// 解码入口（目标类型参数化；`T = Self` 为默认目标）。
///
/// derive 为每个 `#[derive(Decode)]` 类型实现 `impl TrDecode for Foo`；本 crate
/// 也为内置叶子类型（15 种原始标量与 `alloc::string::String` 取
/// `Alloc = Global`，`Vec<u8, A>` 与 `str_alloc` 下的 `abs_str::String<A>` 取
/// `Alloc = A`）提供对应规范 [`TokenKind`] 的内置实现。
///
/// 适配器为别的目标类型提供解码，写作 `impl TrDecode<Target> for Adapter`；
/// 若适配器在字段位置可能使用与父上下文不同的 allocator，还需实现
/// [`AdapterDecode`] 描述子上下文投影。
///
/// 1 个 allocator 参数的类型在本 trait 上**不要求** `A: Default` 或 `A: Clone`；
/// 由 [`TrDecodeCtx::Provider`] 决定 allocator 来源。≥2 个 allocator 参数的类型
/// 不生成自身 `TrDecode`。
///
/// # Examples
///
/// 具体 derive 类型上的用法见 `crates/denco_derive/tests/tr_codec_.rs`；类型约束侧可以写：
///
/// ```ignore
/// fn decode<T: TrDecode>(ctx: impl TrDecodeCtx<Alloc = T::Alloc> + Clone)
///     -> impl TrMessageDecoder<Output = T>
/// {
///     T::decoder_with_ctx(ctx)
/// }
/// ```
pub trait TrDecode<T = Self> {
    /// 解码输出中 allocator 类型参数对应的 allocator 类型；0 个参数时为
    /// [`Global`](crate::allocator::Global)。
    type Alloc: Allocator;

    /// 用 `ctx` 构造格式无关的解码 parser（其 `Output = T`）。
    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>;

    /// 字段缺失时可使用的初值（deser 风格）；`None` 表示该 codec 没有缺省值。
    ///
    /// 只在字段缺失时惰性调用；显式 null 不触发本方法。`#[denco(default)]`
    /// 优先于本方法。需要分配器构造初值时从 `ctx` 取得。
    fn initial_value<C>(ctx: &C) -> Option<T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        let _ = ctx;
        None
    }
}

/// 适配器的解码子上下文策略。
///
/// 适配器在字段/容器位置解码时，可能需要与父上下文不同的 allocator：
///
/// - **Global 子上下文**：适配器 `TrDecode::Alloc = Global`，从父配置构造
///   [`DecodeCtx<Global, DefaultProvider>`]；
/// - **同 allocator 子上下文**：适配器 `TrDecode::Alloc = 父 Alloc`，克隆父上下文。
///
/// `type Ctx<C>` 由适配器实现选择；`decode_ctx` 从父上下文构造它。derive 与通用
/// 容器组合器统一通过本 trait 构造子机，从而避免在类型系统里做不可靠的自动推断。
///
/// # Examples
///
/// 叶子适配器（`Alloc = Global`）的典型实现：
///
/// ```
/// use abs_denco::message::{
///     AdapterDecode, DecodeAction, DecodeCtx, TagWidth, TokenEvent, TokenKind,
///     TrDecode, TrDecodeCtx, TrMessageDecoder, TrMessageError, ValueRef,
/// };
/// use std::alloc::Global;
///
/// struct U8AsUnit;
///
/// struct UnitDecoder;
/// impl TrMessageDecoder for UnitDecoder {
///     type Output = u8;
///     const TAG_WIDTH: TagWidth = TagWidth::U16;
///     fn start(&self) -> DecodeAction { DecodeAction::NeedValue { kind: TokenKind::U8 } }
///     fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
///         match event {
///             TokenEvent::Value { kind: TokenKind::U8, value: ValueRef::U8(_) } => Ok(DecodeAction::Done),
///             _ => Err(TrMessageError::WrongType),
///         }
///     }
///     fn finish(self) -> Result<u8, Self> { Ok(0) }
/// }
///
/// impl TrDecode<u8> for U8AsUnit {
///     type Alloc = Global;
///     fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = u8>
///     where
///         C: TrDecodeCtx<Alloc = Global>,
///     { UnitDecoder }
/// }
///
/// impl<Outer: core::alloc::Allocator> AdapterDecode<Outer, u8> for U8AsUnit {
///     type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, abs_denco::message::DefaultProvider>;
///     fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
///         DecodeCtx::default_alloc(parent.message_config())
///     }
/// }
/// ```
pub trait AdapterDecode<Outer: Allocator, T>: TrDecode<T> {
    /// 适配器所需的子上下文类型。
    type Ctx<C: TrDecodeCtx<Alloc = Outer>>: TrDecodeCtx<Alloc = Self::Alloc>;

    /// 从父上下文构造适配器子上下文。
    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C>;
}

/// 「可作为自由 map key」的叶子形状用户类型。
///
/// 自由 map 的 key 在 wire 上只占一个 leaf token（String 或整数族）。derive
/// 无法展开用户类型的 wire，因此 key 的形状与编码投影由本 trait 声明：
///
/// - [`KINDS`](Self::KINDS)：token 层可接受的 concrete kind 集合，解码时映射成
///   [`ElemKind::ValueOneOf`](crate::message::ElemKind::ValueOneOf)；
/// - [`key_ref`](Self::key_ref)：编码时借出（或合成 owned）当前 key 的 concrete
///   kind 与值。
///
/// 本 trait 以 [`TrDecode`] 为父 trait：解码用
/// [`TrDecode::decoder_with_ctx`] 构造 key 子机，再把 key 位置的
/// [`TokenEvent::Value`](crate::message::TokenEvent::Value) 喂给它产出 key。
///
/// # 由 derive 生成
///
/// `#[derive(Decode)]` 会为**无 tag** 且**所有 variant 都是 String / 整数叶子**
/// 的 enum 自动实现本 trait（例如
/// `enum Key<A> { Num(u16), Text(abs_str::String<A>) }`）。其它形状（unit /
/// bool / float / `Bytes` variant、带 tag 的 enum）不生成，因此把它们放进
/// `BTreeMap` / `HashMap` 的 key 位置会得到 `TrMapKey` 未实现的编译错误。
///
/// 手写 codec 的类型可以手动实现 `TrDecode` + `TrMapKey`：`KINDS` 必须与
/// `decoder_with_ctx` 的起始动作一致，`key_ref` 返回的 concrete kind 必须属于
/// `KINDS`。
///
/// # 格式支持
///
/// MessagePack 按 concrete kind 写出整数或字符串，因此 `u16 | str` 这类无 tag
/// 联合可以无损往返。JSON 对象 key 恒为字符串，联合无法区分 `"42"` 是整数
/// 还是字符串；JSON 的解码与编码都报 `UnsupportedMapKey`。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{
///     DecodeAction, EncodeValue, TagWidth, TokenEvent, TokenKind, TokenKindMask, TrDecode,
///     TrDecodeCtx, TrMapKey, TrMessageDecoder, TrMessageError, ValueRef,
/// };
/// use std::alloc::Global;
///
/// /// `u16` 形状的 key。
/// struct NumKey(u16);
///
/// struct NumKeyDecoder {
///     got_: Option<NumKey>,
/// }
///
/// impl TrMessageDecoder for NumKeyDecoder {
///     type Output = NumKey;
///
///     const TAG_WIDTH: TagWidth = TagWidth::U16;
///
///     fn start(&self) -> DecodeAction {
///         DecodeAction::NeedValueOneOf { kinds: TokenKindMask::U16 }
///     }
///
///     fn on_event(
///         &mut self,
///         event: TokenEvent<'_>,
///     ) -> Result<DecodeAction, TrMessageError> {
///         match event {
///             TokenEvent::Value {
///                 kind: TokenKind::U16,
///                 value: ValueRef::U16(value),
///             } => {
///                 self.got_ = Some(NumKey(value));
///                 Ok(DecodeAction::Done)
///             }
///             _ => Err(TrMessageError::WrongType),
///         }
///     }
///
///     fn finish(self) -> Result<Self::Output, Self> {
///         match self.got_ {
///             Some(key) => Ok(key),
///             None => Err(self),
///         }
///     }
/// }
///
/// impl TrDecode for NumKey {
///     type Alloc = Global;
///
///     fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = Self>
///     where
///         C: TrDecodeCtx<Alloc = Self::Alloc>,
///     {
///         NumKeyDecoder { got_: None }
///     }
/// }
///
/// impl TrMapKey for NumKey {
///     const KINDS: TokenKindMask = TokenKindMask::U16;
///
///     fn key_ref(&self) -> (TokenKind, EncodeValue<'_>) {
///         (TokenKind::U16, EncodeValue::U16(self.0))
///     }
/// }
///
/// assert!(NumKey::KINDS.contains(TokenKind::U16));
/// assert_eq!(NumKey(7).key_ref().0, TokenKind::U16);
/// ```
pub trait TrMapKey: TrDecode + Sized {
    /// wire 上可能出现的 concrete key kind 集合（只含 String 与整数 kind）。
    const KINDS: TokenKindMask;

    /// 借出（或合成 owned）当前 key 的 concrete kind 与值。
    ///
    /// 返回的 kind 必须属于 [`KINDS`](Self::KINDS)；map 编码据此生成
    /// [`EncodeAction::WriteEntryBeginOneOf`](crate::message::EncodeAction::WriteEntryBeginOneOf)。
    fn key_ref(&self) -> (TokenKind, EncodeValue<'_>);
}

#[cfg(test)]
mod tests_ {
    use super::{
        AdapterDecode, DecodeCtx, DynamicBudget, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx,
        TrEncodeExt, TrMessageEncoder,
    };
    use crate::allocator::Global;
    use crate::message::AllocProvider;
    use crate::message::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy};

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

    /// 验证 `DecodeCtx::value` 返回配置、provider 与默认动态预算。
    /// Verify `DecodeCtx::value` exposes config, provider and the default dynamic budget.
    ///
    /// - 目标 / Goal：`message_config()` 等于构造时的配置，`provider().alloc()` 可用，
    ///   预算为默认 1 MiB。
    ///   / `message_config()` equals the constructed config, the provider yields an
    ///   allocator and the budget is the 1 MiB default.
    /// - 手段 / Method：以 `Global` 构造 `value` 上下文，读取配置、allocator 与预算。
    ///   / Build a `value` context with `Global` and sample config, allocator, budget.
    /// - 判定 / Criteria：配置相等，取到的 allocator 可正常分配，预算等于默认值。
    ///   / The config matches, the allocator is usable and the budget equals the default.
    #[test]
    fn decode_ctx_value_() {
        let config = config_();
        let ctx = DecodeCtx::value(config, Global);
        assert_eq!(ctx.message_config(), config);
        let _: Global = ctx.provider().alloc();
        assert_eq!(ctx.dynamic_budget(), DynamicBudget::default());
    }

    /// 验证 `DecodeCtx::default_alloc` 从 `Default` 取 allocator。
    /// Verify `DecodeCtx::default_alloc` samples the allocator from `Default`.
    ///
    /// - 目标 / Goal：不传 allocator 值也能构造上下文并取到 `Global`。
    ///   / A context can be built without passing an allocator value and still sample `Global`.
    /// - 手段 / Method：以 `Global` 调用 `default_alloc`。
    ///   / Call `default_alloc` with `Global`.
    /// - 判定 / Criteria：配置相等，provider 返回可用 allocator。
    ///   / The config matches and the provider returns a usable allocator.
    #[test]
    fn decode_ctx_default_() {
        let config = config_();
        let ctx = DecodeCtx::<Global, _>::default_alloc(config);
        assert_eq!(ctx.message_config(), config);
        let _: Global = ctx.provider().alloc();
    }

    /// 验证 `DecodeCtx::with_dynamic_budget` 覆盖默认预算且克隆后保持。
    /// Verify `with_dynamic_budget` overrides the default budget and survives cloning.
    ///
    /// - 目标 / Goal：显式预算被保存，`TrDecodeCtx::dynamic_budget` 返回新值，克隆保真。
    ///   / The explicit budget is stored, `dynamic_budget` returns it and clones keep it.
    /// - 手段 / Method：构造上下文后链式设置 64 字节预算并克隆。
    ///   / Chain `with_dynamic_budget(64)` and clone the context.
    /// - 判定 / Criteria：两者预算都是 64 字节。
    ///   / Both budgets equal 64 bytes.
    #[test]
    fn decode_ctx_dynamic_budget_() {
        let config = config_();
        let ctx = DecodeCtx::value(config, Global).with_dynamic_budget(DynamicBudget::new(64usize));
        let cloned = ctx.clone();
        assert_eq!(ctx.dynamic_budget().max_buffer_bytes, 64usize);
        assert_eq!(
            TrDecodeCtx::dynamic_budget(&cloned).max_buffer_bytes,
            64usize
        );
    }

    /// 验证 `MessageConfig` 自身实现 `TrEncodeCtx`。
    /// Verify `MessageConfig` itself implements `TrEncodeCtx`.
    ///
    /// - 目标 / Goal：编码 ctx 可以直接用配置值。
    ///   / The encode context can be the config value directly.
    /// - 手段 / Method：对配置调用 `message_config()`。
    ///   / Call `message_config()` on the config.
    /// - 判定 / Criteria：返回同一份配置。
    ///   / It returns the same config.
    #[test]
    fn message_config_is_encode_ctx_() {
        let config = config_();
        assert_eq!(config.message_config(), config);
    }

    /// 验证 `TrEncodeExt` 扩展方法可用于自身实现的叶子类型。
    /// Verify `TrEncodeExt` supports method-call syntax for self-implemented leaves.
    ///
    /// - 目标 / Goal：`7u16.encoder_with_ctx(config)` 与 UFCS 入口产生同一首个动作。
    ///   / `7u16.encoder_with_ctx(config)` yields the same first action as UFCS.
    /// - 手段 / Method：分别用扩展方法与 `<u16 as TrEncode<u16>>::encoder_with_ctx`
    ///   构造 generator 并比较首个动作。
    ///   / Build generators via the extension method and UFCS and compare first actions.
    /// - 判定 / Criteria：两者首个动作相等且为 `WriteValue` U16 7。
    ///   / Both first actions are equal and are `WriteValue` U16 7.
    #[test]
    fn tr_encode_ext_method_call_() {
        let config = config_();
        let mut ext_generator = 7u16.encoder_with_ctx(config);
        let mut ufcs_generator = <u16 as TrEncode<u16>>::encoder_with_ctx(&7u16, config);
        assert_eq!(ext_generator.next(), ufcs_generator.next());
        assert!(matches!(
            ext_generator.next(),
            crate::message::EncodeAction::WriteValue {
                kind: crate::message::TokenKind::U16,
                ..
            }
        ));
    }

    /// 验证 `AdapterDecode` 可把父上下文投影为 Global 子上下文。
    /// Verify `AdapterDecode` projects a parent context into a Global child context.
    ///
    /// - 目标 / Goal：模拟叶子适配器（`Alloc = Global`）在任意父 allocator 下都能
    ///   构造出 `Alloc = Global` 的子上下文。
    ///   / A leaf-like adapter (`Alloc = Global`) can build a `Global` child context
    ///   under any parent allocator.
    /// - 手段 / Method：本地定义仅实现 `DecodeCtx<Global, _>` 目标的适配器，调用
    ///   `decode_ctx` 后断言子上下文 `Alloc = Global` 且配置一致。
    ///   / Define a local adapter whose target allocator is `Global`; call
    ///   `decode_ctx` and assert the child allocator and config.
    /// - 判定 / Criteria：子上下文 `message_config` 与父一致，类型为 Globalless。
    ///   / Child config matches the parent and the allocator type is `Global`.
    #[test]
    fn adapter_decode_global_child_ctx_() {
        use crate::message::TrMessageDecoder;

        struct LeafLike;
        struct LeafMachine;
        impl TrMessageDecoder for LeafMachine {
            type Output = u8;
            const TAG_WIDTH: crate::message::TagWidth = crate::message::TagWidth::U16;
            fn start(&self) -> crate::message::DecodeAction {
                crate::message::DecodeAction::Done
            }
            fn on_event(
                &mut self,
                _event: crate::message::TokenEvent<'_>,
            ) -> Result<crate::message::DecodeAction, crate::message::TrMessageError> {
                Ok(crate::message::DecodeAction::Done)
            }
            fn finish(self) -> Result<u8, Self> {
                Ok(0u8)
            }
        }
        impl TrDecode<u8> for LeafLike {
            type Alloc = Global;
            fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = u8>
            where
                C: TrDecodeCtx<Alloc = Global>,
            {
                LeafMachine
            }
        }
        impl<Outer: core::alloc::Allocator> AdapterDecode<Outer, u8> for LeafLike {
            type Ctx<C: TrDecodeCtx<Alloc = Outer>> =
                DecodeCtx<Global, crate::message::DefaultProvider>;
            fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
                DecodeCtx::default_alloc(parent.message_config())
            }
        }

        let config = config_();
        let parent = DecodeCtx::value(config, Global);
        let child = <LeafLike as AdapterDecode<Global, u8>>::decode_ctx(&parent);
        assert_eq!(child.message_config(), config);
        let _: Global = child.provider().alloc();
        let _ = <LeafLike as TrDecode<u8>>::decoder_with_ctx(child);
    }
}
