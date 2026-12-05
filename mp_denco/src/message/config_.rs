//! MP 格式级配置：struct wire 布局 + enum variant 标识表示 + 复合层消息语义配置。
//!
//! 布局（`MpStructLayout`）是 **format 级**配置：同一份用户类型可以用 map+tag、
//! map+name 或 array+位置 三种 wire 表示。`option_repr` 等语义策略属于
//! **message 级**配置（`abs_denco::message::MessageConfig`），由格式 crate 明确
//! 选择默认值，复合层不猜格式。
//!
//! enum variant 标识的表示（[`MpVariantRepr`]）也是 **format 级**配置：默认
//! [`MpVariantRepr::Tagged`] 保持 denco 私有 wire（固定宽度整数 tag），另外两种
//! opt-in 表示（[`MpVariantRepr::NameArray`] / [`MpVariantRepr::IndexMin`]）用于
//! 与主流 MP 库语义互解。选择后两种表示时，derive 的 `TAG_WIDTH`
//! （`abs_denco::message::TagWidth`）不再约束 variant 标识的 wire 宽度，只约束
//! `MapTag` 布局与 struct-variant 的字段 key（以及普通字段的固定宽度 key）。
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

/// MP enum 的 variant 标识 wire 表示。
///
/// enum 的外层容器恒为 derive 生成的 2 元数组（`fixarray(2)`），本枚举只决定
/// 第一个元素（variant 标识）的编码；第二个元素仍是 payload（unit variant 写
/// `nil`）。三种表示的 wire（以 `Kind::Num(42)` 为例）：
///
/// | 表示 | wire | 说明 |
/// | --- | --- | --- |
/// | [`Tagged`](Self::Tagged) | `92 cd 00 01 2a` | 默认：固定宽度整数 tag（u16 `0xcd`+2B / u32 `0xce`+4B） |
/// | [`NameArray`](Self::NameArray) | `92 a3 4e 75 6d 2a` | variant 名写成 MP `str`，与 denco JSON enum 同构 |
/// | [`IndexMin`](Self::IndexMin) | `92 01 2a` | 最小宽度整数索引（`#[denco(tag = N)]` 显式给出跨端索引） |
///
/// `Tagged` 是 denco 私有原生布局，保持既有 wire 与测试不变；另两种表示是
/// opt-in 的兼容路径。选择 `NameArray` / `IndexMin` 后，`TAG_WIDTH` 不再约束
/// variant 标识，只约束 `MapTag` 布局与 struct-variant 的字段 key。
///
/// `IndexMin` 默认仍使用 `FNV-1a(variant_name)` 截断值作为索引；跨语言消费时
/// 必须用 `#[denco(tag = N)]` 显式给出索引，否则索引值只对 denco 自身有意义。
///
/// # Examples
///
/// ```
/// use mp_denco::message::{MpFormatConfig, MpVariantRepr};
///
/// // 默认配置保持固定宽度 tag（既有 wire 不变）。
/// // The default config keeps fixed-width tags (existing wire unchanged).
/// let tagged = MpFormatConfig::map_tag_default();
/// assert_eq!(tagged.variant, MpVariantRepr::Tagged);
///
/// // 兼容 preset 切换为名字型 variant。
/// // The compat presets switch to name-based variants.
/// let array = MpFormatConfig::array_compat();
/// assert_eq!(array.variant, MpVariantRepr::NameArray);
/// let map_name = MpFormatConfig::map_name_compat();
/// assert_eq!(map_name.variant, MpVariantRepr::NameArray);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpVariantRepr {
    /// 默认：固定宽度整数 tag（`TAG_WIDTH` 决定 u16 `0xcd`+2B / u32 `0xce`+4B）。
    ///
    /// 这是 denco 私有原生布局，保持既有 wire 与全部既有测试不变。
    Tagged,
    /// variant 名写成 MP `str`：`[str("Variant"), payload]`（unit 的 payload 是
    /// `nil`）。
    ///
    /// 与 denco JSON enum 的 `["Variant", payload]` 同构；消费方按「数组首元素取
    /// 名字、第二元素取 payload」手写分派即可语义互解（无库原生同形）。
    NameArray,
    /// 最小宽度整数索引：`[最小宽度整数索引, payload]`。
    ///
    /// 索引值来自 variant 的整数 tag：`#[denco(tag = N)]` 显式指定，未指定时是
    /// `FNV-1a(variant_name)` 截断值（只对 denco 自身可预测）。形状最接近
    /// C# MessagePack-CSharp `[Union(N)]` 的 `[tag, payload]` 表示。
    IndexMin,
}

/// MP 格式级配置：struct 布局 + enum variant 表示 + 复合层消息语义配置。
///
/// # Examples
///
/// ```
/// use abs_denco::message::OptionRepr;
/// use mp_denco::message::{MpFormatConfig, MpVariantRepr};
///
/// // 组合既有配置与新的 variant 表示。
/// // Combine the existing config with the new variant representation.
/// let config = MpFormatConfig::map_tag_default()
///     .with_option_repr(OptionRepr::Null)
///     .with_variant_repr(MpVariantRepr::NameArray);
/// assert_eq!(config.message.option_repr, OptionRepr::Null);
/// assert_eq!(config.variant, MpVariantRepr::NameArray);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MpFormatConfig {
    /// struct 的 wire 布局。
    pub layout: MpStructLayout,
    /// 复合层消息语义配置（order/unknown/duplicate/option_repr）。
    pub message: MessageConfig,
    /// enum variant 标识的 wire 表示（默认 [`MpVariantRepr::Tagged`]）。
    ///
    /// 只影响 enum 的 variant 标识；`MapTag` 布局的字段 key 与 `OptionRepr`
    /// 等语义策略不受影响。
    pub variant: MpVariantRepr,
}

impl MpFormatConfig {
    /// 用 layout 与消息配置构造；variant 表示默认为 [`MpVariantRepr::Tagged`]。
    ///
    /// 签名与既有版本保持一致（默认 wire 不变）；如需切换 variant 表示，用
    /// [`with_variant_repr`](Self::with_variant_repr) 或兼容 preset。
    pub const fn new(layout: MpStructLayout, message: MessageConfig) -> Self {
        MpFormatConfig {
            layout,
            message,
            variant: MpVariantRepr::Tagged,
        }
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
        MpFormatConfig::new(self.layout, message).with_variant_repr(self.variant)
    }

    /// 替换 enum variant 标识的表示，返回新配置。
    ///
    /// variant 表示与 struct 布局正交：`IndexMin` 也可以配 `MapTag`；「无 MP
    /// Tag」的兼容目标通常配 [`MpStructLayout::Array`] 或
    /// [`MpStructLayout::MapName`]（见 [`array_compat`](Self::array_compat) /
    /// [`map_name_compat`](Self::map_name_compat)）。
    ///
    /// # Examples
    ///
    /// ```
    /// use mp_denco::message::{MpFormatConfig, MpVariantRepr};
    ///
    /// // 在任意既有配置上切换 variant 表示。
    /// // Switch the variant representation on any existing config.
    /// let config = MpFormatConfig::map_name_default()
    ///     .with_variant_repr(MpVariantRepr::IndexMin);
    /// assert_eq!(config.variant, MpVariantRepr::IndexMin);
    /// assert_eq!(config.layout, MpFormatConfig::map_name_default().layout);
    /// ```
    pub const fn with_variant_repr(self, variant: MpVariantRepr) -> Self {
        MpFormatConfig {
            layout: self.layout,
            message: self.message,
            variant,
        }
    }

    /// 兼容 preset：`Array` 布局 + `OptionRepr::Null` + `NameArray` variant。
    ///
    /// 对应主流库的「struct→array、None→nil、enum 名字」语义组合：
    /// rmp-serde `to_vec`、msgpack-cxx `MSGPACK_DEFINE`、C# `[Key(int)]`、
    /// Go array 编码等。对端需要按 `["Variant", payload]` 手写 enum 分派。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{OptionRepr, OrderPolicy};
    /// use mp_denco::message::{MpFormatConfig, MpStructLayout, MpVariantRepr};
    ///
    /// // 兼容 preset 的完整形状。
    /// // Full shape of the compat preset.
    /// let config = MpFormatConfig::array_compat();
    /// assert_eq!(config.layout, MpStructLayout::Array);
    /// assert_eq!(config.variant, MpVariantRepr::NameArray);
    /// assert_eq!(config.message.option_repr, OptionRepr::Null);
    /// assert_eq!(config.message.order, OrderPolicy::Fixed);
    /// ```
    pub const fn array_compat() -> Self {
        MpFormatConfig::array_default().with_variant_repr(MpVariantRepr::NameArray)
    }

    /// 兼容 preset：`MapName` 布局 + `OptionRepr::Null` + `NameArray` variant。
    ///
    /// 对应主流库的「struct→名字 map、None→nil、enum 名字」语义组合：
    /// rmp-serde `to_vec_named`、msgpack-cxx `MSGPACK_DEFINE_MAP`、Go 默认、
    /// C# `[Key(string)]`、TS object 等。对端需要按 `["Variant", payload]`
    /// 手写 enum 分派。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{OptionRepr, OrderPolicy};
    /// use mp_denco::message::{MpFormatConfig, MpStructLayout, MpVariantRepr};
    ///
    /// // 兼容 preset 的完整形状。
    /// // Full shape of the compat preset.
    /// let config = MpFormatConfig::map_name_compat();
    /// assert_eq!(config.layout, MpStructLayout::MapName);
    /// assert_eq!(config.variant, MpVariantRepr::NameArray);
    /// assert_eq!(config.message.option_repr, OptionRepr::Null);
    /// assert_eq!(config.message.order, OrderPolicy::Any);
    /// ```
    pub const fn map_name_compat() -> Self {
        MpFormatConfig::map_name_default()
            .with_option_repr(OptionRepr::Null)
            .with_variant_repr(MpVariantRepr::NameArray)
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

    use super::{MpFormatConfig, MpStructLayout, MpVariantRepr};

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

    /// 验证 variant 表示的默认值、替换与兼容 preset。
    /// Verify the variant representation default, replacement and compat presets.
    ///
    /// - 目标 / Goal：`new`/三种默认构造都默认 `Tagged`（既有 wire 不变）；
    ///   `with_variant_repr` 只改 variant 字段；`array_compat` /
    ///   `map_name_compat` 是 Array/MapName + Null + NameArray 的组合。
    ///   / `new` and the three defaults use `Tagged` (existing wire unchanged);
    ///   `with_variant_repr` changes only the variant field; the compat presets
    ///   combine Array/MapName + Null + NameArray.
    /// - 手段 / Method：逐构造配置并断言 layout/message/variant 三个字段。
    ///   / Build each config and assert its layout/message/variant fields.
    /// - 判定 / Criteria：默认全是 `Tagged`；替换后 layout/message 不变；preset
    ///   的 variant/option_repr/order 符合文档。
    ///   / Defaults are all `Tagged`; replacement keeps layout/message; preset
    ///   variant/option_repr/order match the documentation.
    #[test]
    fn variant_repr_config_() {
        assert_eq!(
            MpFormatConfig::map_tag_default().variant,
            MpVariantRepr::Tagged
        );
        assert_eq!(
            MpFormatConfig::map_name_default().variant,
            MpVariantRepr::Tagged
        );
        assert_eq!(
            MpFormatConfig::array_default().variant,
            MpVariantRepr::Tagged
        );

        let array = MpFormatConfig::array_default().with_variant_repr(MpVariantRepr::IndexMin);
        assert_eq!(array.variant, MpVariantRepr::IndexMin);
        assert_eq!(array.layout, MpStructLayout::Array);
        assert_eq!(array.message.option_repr, OptionRepr::Null);

        let array_compat = MpFormatConfig::array_compat();
        assert_eq!(array_compat.layout, MpStructLayout::Array);
        assert_eq!(array_compat.message.option_repr, OptionRepr::Null);
        assert_eq!(array_compat.message.order, OrderPolicy::Fixed);
        assert_eq!(array_compat.variant, MpVariantRepr::NameArray);

        let map_name_compat = MpFormatConfig::map_name_compat();
        assert_eq!(map_name_compat.layout, MpStructLayout::MapName);
        assert_eq!(map_name_compat.message.option_repr, OptionRepr::Null);
        assert_eq!(map_name_compat.message.order, OrderPolicy::Any);
        assert_eq!(map_name_compat.variant, MpVariantRepr::NameArray);

        // `with_option_repr` 不应把 variant 表示重置回 `Tagged`。
        // `with_option_repr` must not reset the variant representation to
        // `Tagged`.
        let roundtrip = MpFormatConfig::array_compat().with_option_repr(OptionRepr::Absent);
        assert_eq!(roundtrip.variant, MpVariantRepr::NameArray);
        assert_eq!(roundtrip.message.option_repr, OptionRepr::Absent);
    }
}
