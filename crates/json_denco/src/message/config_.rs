//! JSON 格式级配置：复合层消息语义配置。
//!
//! JSON 只有一种 struct 布局（对象 + 字段名 key），因此格式级配置只承载
//! [`abs_denco::message::MessageConfig`]；`compact_default` 对应紧凑 JSON
//! （无空白输出、任意字段顺序、未知/重复字段报错、`Option` 缺省省略）。
//!
//! 不实现 `Default`：调用方必须显式选择配置（避免默认值悄悄改变语义）。

use abs_denco::message::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy};

#[cfg(feature = "dynamic")]
use abs_denco::dynamic::DecodeAny;

/// JSON 格式级配置。
///
/// # Examples
///
/// ```
/// use json_denco::message::JsonFormatConfig;
///
/// let config = JsonFormatConfig::compact_default();
/// assert_eq!(
///     config.message.option_repr,
///     abs_denco::message::OptionRepr::Absent
/// );
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonFormatConfig {
    /// 复合层消息语义配置（order/unknown/duplicate/option_repr）。
    pub message: MessageConfig,
}

impl JsonFormatConfig {
    /// 用给定的消息语义配置构造。
    pub const fn new(message: MessageConfig) -> Self {
        JsonFormatConfig { message }
    }

    /// 紧凑 JSON 的默认配置：任意字段顺序、未知/重复字段报错、`Option` 缺省省略。
    pub const fn compact_default() -> Self {
        JsonFormatConfig::new(MessageConfig {
            order: OrderPolicy::Any,
            unknown: UnknownPolicy::Error,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Absent,
        })
    }
}

/// JSON 是自描述格式，支持动态协议（`NeedAny` / `NeedAnyElemOrEnd` /
/// `NeedAnyEntryOrEnd` 与 `SourceSpan`），因此满足 [`DecodeAny`] 能力标记。
#[cfg(feature = "dynamic")]
impl DecodeAny for JsonFormatConfig {}

#[cfg(test)]
mod tests_ {
    use abs_denco::message::{DuplicatePolicy, OptionRepr, OrderPolicy, UnknownPolicy};

    use super::JsonFormatConfig;

    /// 验证紧凑 JSON 默认配置的四个策略取值。
    /// Verify the four policy values of the compact-JSON default config.
    ///
    /// - 目标 / Goal：`compact_default()` 给出 Any/Error/Error/Absent。
    ///   / `compact_default()` yields Any/Error/Error/Absent.
    /// - 手段 / Method：构造默认配置并逐字段断言。
    ///   / Construct the default and assert each field.
    /// - 判定 / Criteria：四个策略字段与预期一致；`Copy` 后仍相等。
    ///   / The four policy fields match and the copied config is equal.
    #[test]
    fn compact_default_() {
        let config = JsonFormatConfig::compact_default();
        assert_eq!(config.message.order, OrderPolicy::Any);
        assert_eq!(config.message.unknown, UnknownPolicy::Error);
        assert_eq!(config.message.duplicate, DuplicatePolicy::Error);
        assert_eq!(config.message.option_repr, OptionRepr::Absent);
        let copied = config;
        assert_eq!(config, copied);
    }
}
