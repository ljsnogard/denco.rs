//! 用户类型 codec 入口 trait：把「构造 parser / generator」从 inherent 方法
//! 提升为可约束的用户类型 trait。
//!
//! # 与机器 trait 的分工
//!
//! [`TrMessageDecoder`] / [`TrMessageEncoder`] 是**机器 trait**，由 derive 生成的
//! 私有 parser / generator 实现；本模块的 [`TrDecode`] / [`TrEncode`] 是**用户类型
//! trait**，只负责构造机器：
//!
//! - [`TrDecode::decoder_with_ctx`] 构造一个 `Output = Self` 的
//!   [`TrMessageDecoder`]；
//! - [`TrEncode::encoder_with_ctx`] 构造一个借用 `self` 的
//!   [`TrMessageEncoder`]。
//!
//! format crate 的 wrapper（`MpDecoder` / `JsonDecoder` 等）仍然接收机器 trait
//! 对象，因此本模块不改变既有入口、wire 或状态机。
//!
//! # 上下文
//!
//! - [`TrEncodeCtx`] 只提供 [`MessageConfig`]，按值返回（配置是 `Copy`），避免
//!   generator 的 opaque 类型捕获 ctx 借用；
//! - [`TrDecodeCtx`] 提供 [`MessageConfig`] 与 allocator provider。provider 由
//!   [`AllocProvider`] 抽象：`DefaultProvider` 从 `A::default()` 取值，
//!   `ValueProvider<A>` 克隆显式传入的 allocator。0 个 allocator 参数的类型使用
//!   [`Global`](crate::allocator::Global) 作为占位，1 个 allocator 参数的类型由
//!   ctx 选择 provider；≥2 个 allocator 参数的类型本次不实现 [`TrDecode`]。
//!
//! # 为什么不需要 `TrDecodeSeed`
//!
//! serde 的 `DeserializeSeed` 用来给 `Deserialize` 补一个运行期上下文，因为
//! `Deserialize::deserialize` 本身没有上下文参数。本模块的
//! [`TrDecode::decoder_with_ctx`] 直接接收泛型 ctx，ctx 就是那个“seed”；并且
//! 输出类型恒为 `Self`，不存在“输出类型由 seed 决定”的场景。运行期选择输出
//! 类型、动态 schema、每个元素不同 seed 等需求属于另一层，不在这里引入。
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
    MessageConfig, TokenKind, TokenKindMask, TrMessageDecoder, TrMessageEncoder, ValueRef,
};

/// 编码方向的用户类型上下文。
///
/// 只承载构造 generator 所需的 [`MessageConfig`]；allocator 不参与编码（generator
/// 只借出 `&'v self`）。`message_config` 按值返回，调用方应传入 owned 配置或实现了
/// 本 trait 的 owned 上下文；不要实现成 `&MessageConfig`，否则 generator 的 opaque
/// 类型会捕获该借用。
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

/// 类型的编码入口（用户类型与内置叶子共用）。
///
/// derive 为每个 `#[derive(Encode)]` 类型实现本 trait（内部调用同类型的
/// inherent `denco_encoder` 或改名入口）；本 crate 也为内置叶子类型
/// （`u8..=u128`、`i8..=i128`、`f32`/`f64`、`bool`、`char`、`()`、`&str`、
/// `&[u8]`、`alloc::string::String`、`Vec<u8, A>` 及 `str_alloc` 下的
/// `abs_str::String<A>`）提供对应规范 [`TokenKind`] 的内置实现。
///
/// # Examples
///
/// ```
/// # use abs_denco::message::{MessageConfig, OptionRepr, OrderPolicy,
/// #     TrEncode, TrEncodeCtx, UnknownPolicy, DuplicatePolicy};
/// # use abs_denco::message::{TrMessageEncoder, EncodeAction, TagWidth};
/// # struct Value;
/// # impl TrEncode for Value {
/// #     fn encoder_with_ctx<'v, C>(&'v self, ctx: C)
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
/// let _ = Value.encoder_with_ctx(config);
/// ```
pub trait TrEncode: Sized {
    /// 用 `ctx` 构造借用 `self` 的格式无关 generator（其 `Value = Self`）。
    fn encoder_with_ctx<'v, C>(&'v self, ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v;
}

/// 解码方向的 allocator 提供者上下文。
///
/// `Provider` 决定 1 个 allocator 参数从哪来：`DefaultProvider` 覆盖
/// `A: Allocator + Default`，`ValueProvider<A>` 覆盖 `A: Allocator + Clone`。
/// 0 个 allocator 参数的类型仍要求一个 `Alloc = Global` 的 provider 来满足统一
/// 签名，但 parser 不会读取它。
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
pub trait TrDecodeCtx {
    /// 解码输出中 allocator 类型参数对应的 allocator 类型。
    type Alloc: Allocator;

    /// 产出一个 allocator 值的 provider。
    type Provider: AllocProvider<Self::Alloc> + Clone;

    /// 返回构造 parser 使用的复合层消息配置。
    fn message_config(&self) -> MessageConfig;

    /// 返回 allocator provider；parser 在构造时克隆它并保存。
    fn provider(&self) -> Self::Provider;
}

/// [`TrDecodeCtx`] 的标准实现：持有消息配置与 allocator provider。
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
///     TrDecodeCtx, UnknownPolicy, DuplicatePolicy};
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
/// ```
#[derive(Clone)]
pub struct DecodeCtx<A: Allocator, P: AllocProvider<A> + Clone> {
    config_: MessageConfig,
    provider_: P,
    alloc_marker_: PhantomData<A>,
}

impl<A: Allocator, P: AllocProvider<A> + Clone> DecodeCtx<A, P> {
    /// 用消息配置与任意 allocator provider 构造上下文。
    pub fn new(config: MessageConfig, provider: P) -> Self {
        DecodeCtx {
            config_: config,
            provider_: provider,
            alloc_marker_: PhantomData,
        }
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
}

impl<A: Allocator, P: AllocProvider<A> + Clone> TrEncodeCtx for DecodeCtx<A, P> {
    fn message_config(&self) -> MessageConfig {
        self.config_
    }
}

/// 类型的解码入口（用户类型与内置叶子共用）。
///
/// derive 为每个 `#[derive(Decode)]` 类型实现本 trait（内部调用同类型的
/// inherent 入口：0 allocator 用 `denco_decoder`，1 allocator 用隐藏 provider
/// 入口）；本 crate 也为内置叶子类型（15 种原始标量与 `alloc::string::String`
/// 取 `Alloc = Global`，`Vec<u8, A>` 与 `str_alloc` 下的 `abs_str::String<A>`
/// 取 `Alloc = A`）提供对应规范 [`TokenKind`] 的内置实现。借用切片解码涉及
/// arena 生命周期语义，暂不在内置实现范围内。
///
/// 1 个 allocator 参数的类型在本 trait 上**不要求** `A: Default` 或 `A: Clone`；
/// 由 [`TrDecodeCtx::Provider`] 决定 allocator 来源。≥2 个 allocator 参数的类型
/// 本次不实现本 trait。
///
/// # Examples
///
/// 具体 derive 类型上的用法见 `denco_macro/tests/tr_codec_.rs`；类型约束侧可以写：
///
/// ```ignore
/// fn decode<T: TrDecode>(ctx: impl TrDecodeCtx<Alloc = T::Alloc>)
///     -> impl TrMessageDecoder<Output = T>
/// {
///     T::decoder_with_ctx(ctx)
/// }
/// ```
pub trait TrDecode: Sized {
    /// 解码输出中 allocator 类型参数对应的 allocator 类型；0 个参数时为
    /// [`Global`](crate::allocator::Global)。
    type Alloc: Allocator;

    /// 用 `ctx` 构造格式无关的解码 parser。
    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>;
}

/// 「可作为自由 map key」的叶子形状用户类型。
///
/// 自由 map 的 key 在 wire 上只占一个 leaf token（String 或整数族）。derive
/// 无法展开用户类型的 wire，因此 key 的形状与编码投影由本 trait 声明：
///
/// - [`KINDS`](Self::KINDS)：token 层可接受的 concrete kind 集合，解码时映射成
///   [`ElemKind::ValueOneOf`](crate::message::ElemKind::ValueOneOf)；
/// - [`key_ref`](Self::key_ref)：编码时借出当前 key 的 concrete kind 与值。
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
///     DecodeAction, TagWidth, TokenEvent, TokenKind, TokenKindMask, TrDecode,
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
///     fn key_ref(&self) -> (TokenKind, ValueRef<'_>) {
///         (TokenKind::U16, ValueRef::U16(self.0))
///     }
/// }
///
/// assert!(NumKey::KINDS.contains(TokenKind::U16));
/// assert_eq!(NumKey(7).key_ref().0, TokenKind::U16);
/// ```
pub trait TrMapKey: TrDecode {
    /// wire 上可能出现的 concrete key kind 集合（只含 String 与整数 kind）。
    const KINDS: TokenKindMask;

    /// 借出当前 key 的 concrete kind 与值。
    ///
    /// 返回的 kind 必须属于 [`KINDS`](Self::KINDS)；map 编码据此生成
    /// [`EncodeAction::WriteEntryBeginOneOf`](crate::message::EncodeAction::WriteEntryBeginOneOf)。
    fn key_ref(&self) -> (TokenKind, ValueRef<'_>);
}

#[cfg(test)]
mod tests_ {
    use super::{DecodeCtx, TrEncodeCtx};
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

    /// 验证 `DecodeCtx::value` 返回配置并克隆 allocator provider。
    /// Verify `DecodeCtx::value` exposes the config and clones the allocator provider.
    ///
    /// - 目标 / Goal：`message_config()` 等于构造时的配置，`provider().alloc()` 可用。
    ///   / `message_config()` equals the constructed config and `provider().alloc()` works.
    /// - 手段 / Method：以 `Global` 构造 `value` 上下文，读取配置并取 allocator。
    ///   / Build a `value` context with `Global`, read the config, and sample the allocator.
    /// - 判定 / Criteria：配置相等，取到的 allocator 可正常分配。
    ///   / The config matches and the sampled allocator can allocate.
    #[test]
    fn decode_ctx_value_() {
        let config = config_();
        let ctx = DecodeCtx::value(config, Global);
        assert_eq!(ctx.message_config(), config);
        let _: Global = ctx.provider().alloc();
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
}
