//! 动态内存值 `Value<A>` 与动态解码能力标记 [`DecodeAny`]。
//!
//! `Value<A>` 是格式无关的语义值树：标量保留具体 [`TokenKind`]，字符串使用
//! allocator-aware 的 `abs_str::String<A>`，容器保持输入顺序并**原样保留重复
//! map key**。`Value<A>` 自身实现 `TrDecode` / `TrEncode`，因此可作为派生结构的
//! 字段类型（手写动态状态机，显式栈，不递归调用栈）。
//!
//! # 已知差异
//!
//! - **不保留原始数字文本**：JSON 整数动态解码按 token 层策略收敛为 `U64`/`I64`
//!   （超宽时 `U128`/`I128`），小数 / 指数收敛为 `F64`；MP 按 wire tag 保留具体
//!   整数宽度。因此非规范宽度的整数（例如 MP 上 `Value::U16(5)` 写成 fixint）
//!   往返后会收敛到 token 层选择的 kind，`Value` 的 `PartialEq` 是精确 kind 比较。
//! - `Char` 在 JSON / MP wire 上都按字符串编码，动态解码得到的是 `String`，因此
//!   `Value::Char` 不能经动态通道往返；需要保留时使用 `Recording` 的 typed 重放或
//!   扩展值。
//! - MessagePack 上 `U128` / `I128` 由 leaf codec 写成 `bin16`，动态解码得到
//!   `Value::Bytes`（与 `Char` 同类已知差异）；JSON 侧以十进制字符串/数字编码，
//!   可正常往返。
//! - 显式 null 在动态通道上统一为 `Value::Null`（不保留目标 kind）。
//! - 编码 `Value::Map` 时，非标量 key（`Seq` / `Map`）直接返回
//!   `EncodeAction::Fail(TrMessageError::unsupported("map key"))`；标量 key 交由格式
//!   产品机按能力处理——v0.3 的 JSON / MessagePack 只接受 `String` 与整数 key
//!   （其余报格式侧 `UnsupportedMapKey`）。解码侧 MP 可能接受更宽的标量 key
//!   （bool / float / bin / nil），因此「解码接受、再编码被拒」是格式能力不对称，
//!   `Value` 本身不静默丢弃或改写 key。
//!
//! # map 重复 key 策略
//!
//! `Value` 解码按 `ctx.message_config().duplicate` 处理重复 key（保序按首次出现
//! 顺序）：
//!
//! | 策略 | 行为 |
//! | --- | --- |
//! | `DuplicatePolicy::Error` | 返回 [`TrMessageError::DuplicateField`] |
//! | `DuplicatePolicy::First` | 保留第一次出现的 key 与值，跳过后续重复 |
//! | `DuplicatePolicy::Last` | 保留首次出现的位置，值替换为最后一次出现的值 |
//!
//! `Recording` 不套用该策略：记录树原样保留重复 key，重复 key 的拒绝/去重由
//! 重放目标（typed struct / map）负责。

use alloc::vec::Vec;
use core::{alloc::Allocator, fmt};

use super::{decode_::TreeDecoder_, encode_::TreeEncoder_, extension_::ExtensionValue};
use crate::allocator::Global;
use crate::message::{
    TokenKind, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx, TrMessageDecoder, TrMessageEncoder,
    TrMessageError, ValueRef,
};

/// 动态解码能力标记。
///
/// 实现本 trait 表示某格式的 `*FormatConfig` 支持动态动作
/// （[`crate::message::DecodeAction::NeedAny`] /
/// [`crate::message::DecodeAction::NeedAnyElemOrEnd`] /
/// [`crate::message::DecodeAction::NeedAnyEntryOrEnd`]）以及动态动作下的
/// [`crate::message::TokenEvent::SourceSpan`]。它没有任何方法：能力在运行时由动态状态机通过
/// 这些动作驱动，不靠 trait 方法分派。
///
/// `json_denco::JsonFormatConfig` 与 `mp_denco::MpFormatConfig` 在各自
/// `dynamic` feature 下实现本 trait；自定义格式也可实现。非自描述格式不实现，
/// 动态动作请求应返回 [`TrMessageError::unsupported`]。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{DecodeAny, Value};
///
/// struct MyFormatConfig;
/// impl DecodeAny for MyFormatConfig {}
///
/// fn assert_decode_any<T: DecodeAny>() {}
/// assert_decode_any::<MyFormatConfig>();
/// ```
pub trait DecodeAny {}

/// 动态内存值树（`Allocator` 泛型，默认 `Global`）。
///
/// 变体覆盖 null、bool、各宽度整数、浮点、char、字符串、字节串、序列、保序 map
/// 与扩展值。容器使用调用方 allocator `A`；`Map` 为 `Vec<(key, value), A>`，
/// 保留输入顺序与重复 key（重复策略见模块文档）。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{bytes_in, string_in, Value};
/// use std::alloc::Global;
///
/// let text = Value::String(string_in("hello", Global));
/// assert_eq!(text.as_str(), Some("hello"));
///
/// let data = Value::Bytes(bytes_in(&[1u8, 2u8], Global));
/// assert_eq!(data.as_bytes(), Some(&[1u8, 2u8][..]));
///
/// let map = Value::Map(vec![
///     (Value::String(string_in("a", Global)), Value::U32(1)),
///     (Value::String(string_in("b", Global)), Value::Bool(true)),
/// ]);
/// assert_eq!(map.get("b"), Some(&Value::Bool(true)));
/// assert!(map.get("missing").is_none());
/// ```
pub enum Value<A: Allocator = Global> {
    /// 空值（动态通道上的显式 null）。
    Null,
    /// 布尔值。
    Bool(bool),
    /// 无符号 8 位整数。
    U8(u8),
    /// 无符号 16 位整数。
    U16(u16),
    /// 无符号 32 位整数。
    U32(u32),
    /// 无符号 64 位整数。
    U64(u64),
    /// 无符号 128 位整数。
    U128(u128),
    /// 有符号 8 位整数。
    I8(i8),
    /// 有符号 16 位整数。
    I16(i16),
    /// 有符号 32 位整数。
    I32(i32),
    /// 有符号 64 位整数。
    I64(i64),
    /// 有符号 128 位整数。
    I128(i128),
    /// 32 位浮点数。
    F32(f32),
    /// 64 位浮点数。
    F64(f64),
    /// 单个 Unicode 标量。
    Char(char),
    /// UTF-8 字符串（allocator-aware）。
    String(abs_str::String<A>),
    /// 字节串。
    Bytes(Vec<u8, A>),
    /// 序列（保序）。
    Seq(Vec<Value<A>, A>),
    /// 保序 map；保留重复 key（是否去重取决于解码策略或手工构造）。
    Map(Vec<(Value<A>, Value<A>), A>),
    /// 扩展值；编码与重放时降级为 [`ExtensionValue::fallback`]。
    Extension(ExtensionValue<A>),
}

/// 把字符串切片复制进 `abs_str::String<A>`。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::string_in;
/// use std::alloc::Global;
///
/// let text = string_in("hi", Global);
/// assert_eq!(text.as_str(), "hi");
/// ```
pub fn string_in<A: Allocator>(text: &str, alloc: A) -> abs_str::String<A> {
    abs_str::String::from_str_in(text, alloc)
}

/// 把字节切片复制进 `Vec<u8, A>`。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::bytes_in;
/// use std::alloc::Global;
///
/// let bytes = bytes_in(&[1u8, 2u8], Global);
/// assert_eq!(bytes.as_slice(), &[1u8, 2u8][..]);
/// ```
pub fn bytes_in<A: Allocator>(data: &[u8], alloc: A) -> Vec<u8, A> {
    let mut out = Vec::with_capacity_in(data.len(), alloc);
    out.extend_from_slice(data);
    out
}

impl<A: Allocator> Value<A> {
    /// 用 `alloc` 构造 `Value::String`。
    pub fn string(text: &str, alloc: A) -> Self {
        Value::String(string_in(text, alloc))
    }

    /// 用 `alloc` 构造 `Value::Bytes`。
    pub fn bytes(data: &[u8], alloc: A) -> Self {
        Value::Bytes(bytes_in(data, alloc))
    }

    /// 是否为 `Null`。
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// 若为字符串，返回其文本切片。
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(text) => Some(text.as_str()),
            _ => None,
        }
    }

    /// 若为字节串，返回其字节切片。
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(data) => Some(data.as_slice()),
            _ => None,
        }
    }

    /// 若为布尔值，返回其值。
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// 若为无符号整数或非负且有符号整数（可无损放入 `u64`），返回其值。
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::U8(value) => Some(u64::from(*value)),
            Value::U16(value) => Some(u64::from(*value)),
            Value::U32(value) => Some(u64::from(*value)),
            Value::U64(value) => Some(*value),
            Value::U128(value) => u64::try_from(*value).ok(),
            Value::I8(value) => u64::try_from(*value).ok(),
            Value::I16(value) => u64::try_from(*value).ok(),
            Value::I32(value) => u64::try_from(*value).ok(),
            Value::I64(value) => u64::try_from(*value).ok(),
            Value::I128(value) => u64::try_from(*value).ok(),
            _ => None,
        }
    }

    /// 若有符号整数或可无损放入 `i64` 的无符号整数，返回其值。
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::I8(value) => Some(i64::from(*value)),
            Value::I16(value) => Some(i64::from(*value)),
            Value::I32(value) => Some(i64::from(*value)),
            Value::I64(value) => Some(*value),
            Value::I128(value) => i64::try_from(*value).ok(),
            Value::U8(value) => Some(i64::from(*value)),
            Value::U16(value) => Some(i64::from(*value)),
            Value::U32(value) => Some(i64::from(*value)),
            Value::U64(value) => i64::try_from(*value).ok(),
            Value::U128(value) => i64::try_from(*value).ok(),
            _ => None,
        }
    }

    /// 若为浮点数，返回 `f64` 值（`F32` 会扩宽）。
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::F32(value) => Some(f64::from(*value)),
            Value::F64(value) => Some(*value),
            _ => None,
        }
    }

    /// 若为序列，返回元素切片。
    pub fn as_seq(&self) -> Option<&[Value<A>]> {
        match self {
            Value::Seq(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    /// 若为 map，返回保序 entry 切片。
    pub fn as_map(&self) -> Option<&[(Value<A>, Value<A>)]> {
        match self {
            Value::Map(entries) => Some(entries.as_slice()),
            _ => None,
        }
    }

    /// 若为序列，取走其元素容器。
    pub fn into_seq(self) -> Option<Vec<Value<A>, A>> {
        match self {
            Value::Seq(items) => Some(items),
            _ => None,
        }
    }

    /// 若为 map，取走其 entry 容器。
    #[allow(clippy::type_complexity)]
    pub fn into_map(self) -> Option<Vec<(Value<A>, Value<A>), A>> {
        match self {
            Value::Map(entries) => Some(entries),
            _ => None,
        }
    }

    /// 在 map 中查找字符串 key 对应的值（按首次出现返回）。
    pub fn get(&self, key: &str) -> Option<&Value<A>> {
        let Value::Map(entries) = self else {
            return None;
        };
        entries.iter().find_map(|(candidate, value)| {
            if candidate.as_str() == Some(key) {
                Some(value)
            } else {
                None
            }
        })
    }

    /// 在序列中按下标取值。
    pub fn get_index(&self, index: usize) -> Option<&Value<A>> {
        match self {
            Value::Seq(items) => items.get(index),
            _ => None,
        }
    }

    /// 在 map 中按 key 的精确 `PartialEq` 查找值（首次匹配）。
    pub fn get_value(&self, key: &Value<A>) -> Option<&Value<A>> {
        let Value::Map(entries) = self else {
            return None;
        };
        entries
            .iter()
            .find_map(|(candidate, value)| (candidate == key).then_some(value))
    }
}

impl<A: Allocator + Clone> Clone for Value<A> {
    fn clone(&self) -> Self {
        match self {
            Value::Null => Value::Null,
            Value::Bool(value) => Value::Bool(*value),
            Value::U8(value) => Value::U8(*value),
            Value::U16(value) => Value::U16(*value),
            Value::U32(value) => Value::U32(*value),
            Value::U64(value) => Value::U64(*value),
            Value::U128(value) => Value::U128(*value),
            Value::I8(value) => Value::I8(*value),
            Value::I16(value) => Value::I16(*value),
            Value::I32(value) => Value::I32(*value),
            Value::I64(value) => Value::I64(*value),
            Value::I128(value) => Value::I128(*value),
            Value::F32(value) => Value::F32(*value),
            Value::F64(value) => Value::F64(*value),
            Value::Char(value) => Value::Char(*value),
            Value::String(value) => Value::String(value.clone()),
            Value::Bytes(value) => Value::Bytes(value.clone()),
            Value::Seq(value) => Value::Seq(value.clone()),
            Value::Map(value) => Value::Map(value.clone()),
            Value::Extension(value) => Value::Extension(value.clone()),
        }
    }
}

impl<A: Allocator> fmt::Debug for Value<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("Null"),
            Value::Bool(value) => f.debug_tuple("Bool").field(value).finish(),
            Value::U8(value) => f.debug_tuple("U8").field(value).finish(),
            Value::U16(value) => f.debug_tuple("U16").field(value).finish(),
            Value::U32(value) => f.debug_tuple("U32").field(value).finish(),
            Value::U64(value) => f.debug_tuple("U64").field(value).finish(),
            Value::U128(value) => f.debug_tuple("U128").field(value).finish(),
            Value::I8(value) => f.debug_tuple("I8").field(value).finish(),
            Value::I16(value) => f.debug_tuple("I16").field(value).finish(),
            Value::I32(value) => f.debug_tuple("I32").field(value).finish(),
            Value::I64(value) => f.debug_tuple("I64").field(value).finish(),
            Value::I128(value) => f.debug_tuple("I128").field(value).finish(),
            Value::F32(value) => f.debug_tuple("F32").field(value).finish(),
            Value::F64(value) => f.debug_tuple("F64").field(value).finish(),
            Value::Char(value) => f.debug_tuple("Char").field(value).finish(),
            Value::String(value) => f.debug_tuple("String").field(&value.as_str()).finish(),
            Value::Bytes(value) => f.debug_tuple("Bytes").field(&value.as_slice()).finish(),
            Value::Seq(value) => f.debug_tuple("Seq").field(value).finish(),
            Value::Map(value) => f.debug_tuple("Map").field(value).finish(),
            Value::Extension(value) => f.debug_tuple("Extension").field(value).finish(),
        }
    }
}

impl<A: Allocator> PartialEq for Value<A> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(left), Value::Bool(right)) => left == right,
            (Value::U8(left), Value::U8(right)) => left == right,
            (Value::U16(left), Value::U16(right)) => left == right,
            (Value::U32(left), Value::U32(right)) => left == right,
            (Value::U64(left), Value::U64(right)) => left == right,
            (Value::U128(left), Value::U128(right)) => left == right,
            (Value::I8(left), Value::I8(right)) => left == right,
            (Value::I16(left), Value::I16(right)) => left == right,
            (Value::I32(left), Value::I32(right)) => left == right,
            (Value::I64(left), Value::I64(right)) => left == right,
            (Value::I128(left), Value::I128(right)) => left == right,
            (Value::F32(left), Value::F32(right)) => left == right,
            (Value::F64(left), Value::F64(right)) => left == right,
            (Value::Char(left), Value::Char(right)) => left == right,
            (Value::String(left), Value::String(right)) => left == right,
            (Value::Bytes(left), Value::Bytes(right)) => left == right,
            (Value::Seq(left), Value::Seq(right)) => left == right,
            (Value::Map(left), Value::Map(right)) => left == right,
            (Value::Extension(left), Value::Extension(right)) => left == right,
            _ => false,
        }
    }
}

macro_rules! value_from_scalar_ {
    ($($ty:ty => $variant:ident),* $(,)?) => {
        $(
            impl<A: Allocator> From<$ty> for Value<A> {
                fn from(value: $ty) -> Self {
                    Value::$variant(value)
                }
            }
        )*
    };
}

value_from_scalar_!(
    bool => Bool,
    u8 => U8,
    u16 => U16,
    u32 => U32,
    u64 => U64,
    u128 => U128,
    i8 => I8,
    i16 => I16,
    i32 => I32,
    i64 => I64,
    i128 => I128,
    f32 => F32,
    f64 => F64,
    char => Char,
);

impl<A: Allocator> From<()> for Value<A> {
    fn from((): ()) -> Self {
        Value::Null
    }
}

impl<A: Allocator> TrDecode for Value<A> {
    type Alloc = A;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        // `Value` 是显式内存值，不套用动态缓冲预算；重复 key 策略来自配置。
        TreeDecoder_::new_(ctx.provider(), None, Some(ctx.message_config().duplicate))
    }
}

impl<A: Allocator> TrEncode for Value<A> {
    fn encoder_with_ctx<'v, C>(value: &'v Self, ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        TreeEncoder_::new_(value, ctx.message_config())
    }
}

//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// derive 嵌套用户类型入口
//== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
//
// derive 对字段 / 容器元素位置的用户类型子机调用 inherent
// `denco_encoder` / `denco_decoder` / `__denco_decoder_in_`。`Value<A>` 是手写
// codec（无 derive 生成物），所以在 `dynamic` feature 下补同名入口，使其可以
// 直接作为派生结构的字段或容器元素类型（父机只转发 `NeedAny*`/事件，不展开
// schema）。语义与 `TrEncode`/`TrDecode` 实现完全一致。

impl<A: Allocator> Value<A> {
    /// 构造格式无关 generator（derive 嵌套用户类型入口）。
    #[doc(hidden)]
    pub fn denco_encoder<'v>(
        &'v self,
        config: &crate::message::MessageConfig,
    ) -> impl TrMessageEncoder<'v, Value = Self> + use<'v, A> {
        <Self as TrEncode<Self>>::encoder_with_ctx(self, *config)
    }

    /// 用显式 allocator provider 构造 parser（derive 嵌套用户类型入口）。
    #[doc(hidden)]
    pub fn __denco_decoder_in_<P: crate::message::AllocProvider<A> + Clone>(
        provider: P,
        config: &crate::message::MessageConfig,
    ) -> impl TrMessageDecoder<Output = Self> + use<A, P> {
        <Self as TrDecode<Self>>::decoder_with_ctx(crate::message::DecodeCtx::new(
            *config, provider,
        ))
    }
}

impl<A: Allocator + Default> Value<A> {
    /// 构造格式无关 parser（derive 嵌套用户类型入口；allocator 取 `A::default()`）。
    #[doc(hidden)]
    pub fn denco_decoder(
        config: &crate::message::MessageConfig,
    ) -> impl TrMessageDecoder<Output = Self> + use<A> {
        <Self as TrDecode<Self>>::decoder_with_ctx(crate::message::DecodeCtx::<
            A,
            crate::message::DefaultProvider,
        >::default_alloc(*config))
    }
}

impl<A: Allocator + Clone> Value<A> {
    /// 用显式 allocator 值构造 parser（derive 嵌套用户类型入口）。
    #[doc(hidden)]
    pub fn denco_decoder_in(
        alloc: A,
        config: &crate::message::MessageConfig,
    ) -> impl TrMessageDecoder<Output = Self> + use<A> {
        <Self as TrDecode<Self>>::decoder_with_ctx(crate::message::DecodeCtx::value(*config, alloc))
    }
}

/// 供 `decode_` 模块使用的辅助：把 `ValueRef` 标量转成 `Value`。
///
/// `kind` 与 `value` 变体必须一致（`Null` 事件容忍任意 kind，见模块文档）。
pub(super) fn scalar_value_<A: Allocator>(
    kind: TokenKind,
    value: ValueRef<'_>,
    alloc: A,
) -> Result<Value<A>, TrMessageError> {
    let _ = kind;
    match value {
        ValueRef::Null => Ok(Value::Null),
        ValueRef::Bool(value) => Ok(Value::Bool(value)),
        ValueRef::U8(value) => Ok(Value::U8(value)),
        ValueRef::U16(value) => Ok(Value::U16(value)),
        ValueRef::U32(value) => Ok(Value::U32(value)),
        ValueRef::U64(value) => Ok(Value::U64(value)),
        ValueRef::U128(value) => Ok(Value::U128(value)),
        ValueRef::I8(value) => Ok(Value::I8(value)),
        ValueRef::I16(value) => Ok(Value::I16(value)),
        ValueRef::I32(value) => Ok(Value::I32(value)),
        ValueRef::I64(value) => Ok(Value::I64(value)),
        ValueRef::I128(value) => Ok(Value::I128(value)),
        ValueRef::F32(value) => Ok(Value::F32(value)),
        ValueRef::F64(value) => Ok(Value::F64(value)),
        ValueRef::Char(value) => Ok(Value::Char(value)),
        ValueRef::String(text) => Ok(Value::String(string_in(text, alloc))),
        ValueRef::Bytes(data) => Ok(Value::Bytes(bytes_in(data, alloc))),
    }
}
