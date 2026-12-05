//! MP 格式级配置：struct wire 布局 + 复合层消息语义配置。
//!
//! 布局（`MpStructLayout`）是 **format 级**配置：同一份用户类型可以用 map+tag、
//! map+name 或 array+位置 三种 wire 表示。`option_repr` 等语义策略属于
//! **message 级**配置（`abs_denco::message::MessageConfig`），由格式 crate 明确
//! 选择默认值，复合层不猜格式。
//!
//! 本模块不实现 `Default`：调用方必须显式选择 layout（避免默认值悄悄改变 wire）。

use abs_denco::message::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy};

/// MP struct 的 wire 布局。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpStructLayout {
    /// map 头 + 固定宽度 tag key（`TAG_WIDTH` 决定 u16/u32）。
    MapTag,
    /// map 头 + MP `str` 字段名 key。
    MapName,
    /// array 头 + 位置 key（`FieldKey::Index`，wire 上无 key 字节）。
    Array,
}

/// MP 格式级配置：struct 布局 + 复合层消息语义配置。
///
/// # Examples
///
/// ```
/// use abs_denco::message::OptionRepr;
/// use mp_denco::message::MpFormatConfig;
///
/// let config = MpFormatConfig::map_tag_default().with_option_repr(OptionRepr::Null);
/// assert_eq!(config.message.option_repr, OptionRepr::Null);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MpFormatConfig {
    /// struct 的 wire 布局。
    pub layout: MpStructLayout,
    /// 复合层消息语义配置（order/unknown/duplicate/option_repr）。
    pub message: MessageConfig,
}

impl MpFormatConfig {
    /// 用 layout 与消息配置构造。
    pub const fn new(layout: MpStructLayout, message: MessageConfig) -> Self {
        MpFormatConfig { layout, message }
    }

    /// MapTag 布局的默认配置：任意字段顺序、未知/重复报错、`Option` 缺省省略。
    pub const fn map_tag_default() -> Self {
        MpFormatConfig::new(MpStructLayout::MapTag, map_message_config_())
    }

    /// MapName 布局的默认配置：任意字段顺序、未知/重复报错、`Option` 缺省省略。
    pub const fn map_name_default() -> Self {
        MpFormatConfig::new(MpStructLayout::MapName, map_message_config_())
    }

    /// Array 布局的默认配置：固定顺序（位置 key）、未知/重复报错、
    /// `Option` 用 nil 占位。
    ///
    /// 位置布局没有字段名，`Option::None` 若省略会让后续位置整体错位，因此默认
    /// 必须用 nil（`0xc0`）显式占位；这与设计文档「MP Array = Fixed + Null」和
    /// 主流库默认（rmp `to_vec`、msgpack-cxx `MSGPACK_DEFINE` 等）一致。
    pub const fn array_default() -> Self {
        MpFormatConfig::new(MpStructLayout::Array, array_message_config_())
    }

    /// 替换 `Option` 表示法，返回新配置。
    pub const fn with_option_repr(self, option_repr: OptionRepr) -> Self {
        let mut message = self.message;
        message.option_repr = option_repr;
        MpFormatConfig::new(self.layout, message)
    }
}

/// map 布局的默认消息语义配置。
const fn map_message_config_() -> MessageConfig {
    MessageConfig {
        order: OrderPolicy::Any,
        unknown: UnknownPolicy::Error,
        duplicate: DuplicatePolicy::Error,
        option_repr: OptionRepr::Absent,
    }
}

/// array（位置）布局的默认消息语义配置：字段必须按声明顺序出现。
///
/// 位置布局必须用 nil 显式占位 `Option::None`，否则元素个数变化会让位置错位，
/// 连 denco 自己都无法回解。
const fn array_message_config_() -> MessageConfig {
    MessageConfig {
        order: OrderPolicy::Fixed,
        unknown: UnknownPolicy::Error,
        duplicate: DuplicatePolicy::Error,
        option_repr: OptionRepr::Null,
    }
}

#[cfg(test)]
mod tests_ {
    use abs_denco::message::{OptionRepr, OrderPolicy};

    use super::{MpFormatConfig, MpStructLayout};

    /// 验证三种布局的便捷构造与 `with_option_repr`。
    /// Verify the convenience constructors for all three layouts and
    /// `with_option_repr`.
    ///
    /// - 目标 / Goal：布局与消息语义组合正确；array 默认固定顺序且 `Option` 用
    ///   nil 占位（`Null`），map 默认任意顺序且 `Option` 缺省省略（`Absent`）。
    ///   / Layout/message combinations are correct; array defaults to fixed order
    ///   with nil placeholders (`Null`), maps default to any order with omitted
    ///   `None` (`Absent`).
    /// - 手段 / Method：分别构造三种默认配置并做属性断言。
    ///   / Construct all three defaults and assert their fields.
    /// - 判定 / Criteria：layout 与 order/option_repr 符合预期；替换 option_repr
    ///   后其他字段不变。
    ///   / layout, order and option_repr match expectations; changing
    ///   option_repr keeps other fields.
    #[test]
    fn format_config_constructors_() {
        let map_tag = MpFormatConfig::map_tag_default();
        assert_eq!(map_tag.layout, MpStructLayout::MapTag);
        assert_eq!(map_tag.message.order, OrderPolicy::Any);
        assert_eq!(map_tag.message.option_repr, OptionRepr::Absent);

        let map_name = MpFormatConfig::map_name_default();
        assert_eq!(map_name.layout, MpStructLayout::MapName);
        assert_eq!(map_name.message.order, OrderPolicy::Any);
        assert_eq!(map_name.message.option_repr, OptionRepr::Absent);

        let array = MpFormatConfig::array_default();
        assert_eq!(array.layout, MpStructLayout::Array);
        assert_eq!(array.message.order, OrderPolicy::Fixed);
        assert_eq!(array.message.option_repr, OptionRepr::Null);

        let null = map_tag.with_option_repr(OptionRepr::Null);
        assert_eq!(null.layout, MpStructLayout::MapTag);
        assert_eq!(null.message.option_repr, OptionRepr::Null);
        assert_eq!(null.message.order, OrderPolicy::Any);
    }
}
