//! 扩展值原子：在动态 `Value` / `Recording` 中保留精确语义，并携带 wire 降级值。
//!
//! v0.3 的 JSON / MessagePack wire 没有原生扩展表示：扩展值在内存值树与记录树中
//! 保留类型身份、载荷与降级值（`fallback`），**上 wire 时一律编码降级值**，解码侧
//! 直接得到降级值（不会再还原为扩展值）。消费方若需要精确语义，可在动态通道中
//! `downcast_ref` 取回类型化载荷；typed 路径默认不感知扩展。
//!
//! 设计定稿见 issue #29（§4）。

use alloc::{boxed::Box, sync::Arc};
use core::{
    alloc::Allocator,
    any::{Any, TypeId},
    fmt,
};

use super::value_::Value;
use crate::allocator::Global;

/// 可放入动态值树的扩展类型。
///
/// 实现者提供稳定的名称（诊断用）与未识别格式时的降级核心值。扩展载荷在
/// `ExtensionValue` 中以 `Arc<dyn Any + Send + Sync>` 保存，因此必须
/// `Any + Send + Sync`。
///
/// # 降级规则
///
/// - `Value::Extension` / `RecordingNode::Extension` 编码时一律编码
///   [`fallback`](Extension::fallback) 返回的 `Value`；
/// - `Recording` 重放到 typed / 动态子机时同样只呈现 fallback（wire 上不存在
///   扩展事件）；
/// - 解码侧永远不会从 wire 构造扩展值：token 层直接发出 fallback。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{Extension, ExtensionValue, Value};
/// use std::alloc::Global;
///
/// /// 带时区偏移的时间戳；wire 上降级为字符串。
/// struct Timestamp(i64);
///
/// impl Extension for Timestamp {
///     const NAME: &'static str = "timestamp";
///
///     fn fallback<A: std::alloc::Allocator + Clone>(&self, alloc: A) -> Value<A> {
///         Value::String(abs_denco::dynamic::string_in(
///             &std::format!("ts:{}", self.0),
///             alloc,
///         ))
///     }
/// }
///
/// let ext = Value::Extension(ExtensionValue::new(
///     Timestamp(7),
///     Value::String(abs_denco::dynamic::string_in("ts:7", Global)),
/// ));
/// match &ext {
///     Value::Extension(value) => {
///         assert_eq!(value.name(), "timestamp");
///         assert_eq!(value.downcast_ref::<Timestamp>().map(|ts| ts.0), Some(7));
///         assert_eq!(value.fallback().as_str(), Some("ts:7"));
///     }
///     _ => panic!("应为扩展值"),
/// }
/// ```
pub trait Extension: Any + Send + Sync {
    /// 扩展的稳定名称（诊断与调试用，不进入 wire）。
    const NAME: &'static str;

    /// 产出无法原生表达该扩展时的降级核心值。
    ///
    /// `alloc` 供构造 `Value<A>` 内的字符串 / 字节 / 容器使用。
    fn fallback<A: Allocator + Clone>(&self, alloc: A) -> Value<A>;
}

/// 动态值树中的扩展原子。
///
/// 保存扩展名称、`TypeId`、`Arc` 载荷与降级 `Value`；克隆后仍共享同一载荷
/// （载荷本身不可变）。`PartialEq` 只比较名称、`TypeId` 与 fallback，不比较
/// 载荷内容（载荷没有通用相等性）。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{Extension, ExtensionValue, Value};
/// use std::alloc::Global;
///
/// struct Port(u16);
///
/// impl Extension for Port {
///     const NAME: &'static str = "port";
///     fn fallback<A: std::alloc::Allocator + Clone>(&self, alloc: A) -> Value<A> {
///         // 标量 fallback 不需要分配。
///         let _ = alloc;
///         Value::U16(self.0)
///     }
/// }
///
/// let value = ExtensionValue::new(Port(8080), Value::<Global>::U16(8080));
/// assert_eq!(value.name(), "port");
/// assert_eq!(value.type_id(), core::any::TypeId::of::<Port>());
/// assert_eq!(value.downcast_ref::<Port>().map(|p| p.0), Some(8080));
/// assert_eq!(value.fallback(), &Value::<Global>::U16(8080));
/// assert!(value.downcast_ref::<u32>().is_none());
/// assert_eq!(value.clone(), value);
/// ```
pub struct ExtensionValue<A: Allocator = Global> {
    name_: &'static str,
    type_id_: TypeId,
    payload_: Arc<dyn Any + Send + Sync>,
    /// 降级值用 `Box` 打破 `Value` ↔ `ExtensionValue` 的递归类型。
    fallback_: Box<Value<A>>,
}

impl<A: Allocator> ExtensionValue<A> {
    /// 用扩展值 `value` 与其降级值 `fallback` 构造扩展原子。
    ///
    /// 名称与 `TypeId` 自动取自 `T`（`T::NAME` / `TypeId::of::<T>()`）。
    pub fn new<T: Extension>(value: T, fallback: Value<A>) -> Self {
        ExtensionValue {
            name_: T::NAME,
            type_id_: TypeId::of::<T>(),
            payload_: Arc::new(value),
            fallback_: Box::new(fallback),
        }
    }

    /// 扩展名称（`T::NAME`）。
    pub fn name(&self) -> &'static str {
        self.name_
    }

    /// 扩展载荷的类型身份。
    pub fn type_id(&self) -> TypeId {
        self.type_id_
    }

    /// 按类型取回载荷引用；类型不匹配时返回 `None`。
    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        if self.type_id_ == TypeId::of::<T>() {
            self.payload_.downcast_ref::<T>()
        } else {
            None
        }
    }

    /// 返回 wire 降级值。
    pub fn fallback(&self) -> &Value<A> {
        &self.fallback_
    }

    /// 消费扩展原子，取走降级值（丢弃载荷）。
    pub fn into_fallback(self) -> Value<A> {
        *self.fallback_
    }
}

impl<A: Allocator + Clone> Clone for ExtensionValue<A> {
    fn clone(&self) -> Self {
        ExtensionValue {
            name_: self.name_,
            type_id_: self.type_id_,
            payload_: Arc::clone(&self.payload_),
            fallback_: self.fallback_.clone(),
        }
    }
}

impl<A: Allocator> fmt::Debug for ExtensionValue<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionValue")
            .field("name", &self.name_)
            .field("fallback", &self.fallback_)
            .finish()
    }
}

impl<A: Allocator> PartialEq for ExtensionValue<A> {
    fn eq(&self, other: &Self) -> bool {
        self.name_ == other.name_
            && self.type_id_ == other.type_id_
            && self.fallback_ == other.fallback_
    }
}
