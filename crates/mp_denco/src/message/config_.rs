//! MP 格式级配置：struct wire 布局 + enum 三维正交表示 + 复合层消息语义配置。
//!
//! 布局（[`MpStructLayout`]）是 **format 级**配置：同一份用户类型可以用 map+tag、
//! map+name 或 array+位置 三种 wire 表示。`option_repr` 等语义策略属于
//! **message 级**配置（`abs_denco::message::MessageConfig`），由格式 crate 明确
//! 选择默认值，复合层不猜格式。
//!
//! enum 表示（[`MpEnumRepr`]）是 **format 级**三维正交配置：
//!
//! | 轴 | 取值 | 说明 |
//! | --- | --- | --- |
//! | 包裹 [`MpEnumWrap`] | `Array2` / `Map1` / `Bare` / `Auto` | `[id,payload]` / `{id:payload}` / id 后直接跟 payload / 解码时按首字节识别 |
//! | 标识 [`MpEnumIdentity`] | `Tagged` / `Name` / `IndexMin` / `Auto` | 固定宽度 FNV tag / MP str 名 / 最小宽度整数索引 / 解码时按标识 token 识别 |
//! | unit payload [`MpUnitPayload`] | `Null` / `EmptyArray` / `EmptyMap` / `Bare` | unit variant 的 payload 留在包裹内写 nil/`[]`/`{}`，或脱出包裹只写标识 |
//!
//! 默认 [`MpEnumRepr::tagged`]（`{Array2, Tagged, Null}`）保持 denco 私有 wire：
//! `[固定宽度 tag, payload]`，unit 写 `nil`。`Auto` **只允许解码**：编码侧遇到
//! `Auto` 报 [`MpEncodeKind::UnsupportedEnumAuto`](crate::MpEncodeKind::UnsupportedEnumAuto)。
//! 选择 `Name` / `IndexMin` 标识时，derive 的 `TAG_WIDTH`
//! （`abs_denco::message::TagWidth`）不再约束 variant 标识的 wire 宽度，只约束
//! `MapTag` 布局与 struct-variant 的字段 key（以及普通字段的固定宽度 key）。
//!
//! [`MpVariantRepr`] 与 [`MpFormatConfig::with_variant_repr`] /
//! [`MpFormatConfig::array_compat`] / [`MpFormatConfig::map_name_compat`] 保留为
//! 兼容 preset：它们映射到 [`MpEnumRepr`] 的具体三维组合（`Tagged` / `NameArray` /
//! `IndexMin` 都是 `{Array2, *, Null}`）。
//!
//! 编码与解码**不对称**：
//!
//! * `unit` 轴只影响编码；解码时 Wrapped 形状（`Array2` / `Map1`）的 unit
//!   payload **宽容**接受 `nil`、空数组 `[]`、空 map `{}`（与 pin 的 `unit`
//!   取值无关），非空数组 / 非空 map 报 `Token(InvalidTag)`。`unit = Bare`
//!   时解码还接受「裸标识」头（rmp-serde 的 unit 形状）；payload 类型为 unit
//!   的 variant 也能从裸标识合成 payload。该宽容用于跨语言兼容读，JSON 侧
//!   则只接受 `null`。
//! * `wrap = Bare` 的 payload variant 在 wire 上是「标识 + payload」两个 MP
//!   值，**不是单个自定界值**：父 struct 配置 `UnknownPolicy::Skip` 或
//!   `DuplicatePolicy::{First,Last}` 跳过这类未知/重复字段值时，`SkipValue`
//!   只会跳过一个 MP 值而漏掉 payload，随后错位报错。`unit = Bare` 不受此
//!   限制（只写标识一个值）。
//!
//! 本模块不实现 `Default`：调用方必须显式选择 layout（避免默认值悄悄改变 wire）。
//!
//! # Breaking（0.x 接受）
//!
//! `MpFormatConfig` 的公开字段由阶段 1 的 `variant: MpVariantRepr` 替换为单一
//! `enum_repr: MpEnumRepr`（字段形态的配置从「一个标识轴」升级为「三个正交轴」）；
//! 结构体字面量构造者需改写字段，[`MpFormatConfig::new`] 签名不变。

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

/// MP enum 的 variant 标识 wire 表示（兼容 preset）。
///
/// 这是阶段 1 引入的「标识轴」便捷类型；阶段 2 起推荐直接用
/// [`MpEnumRepr`] 三维配置，本枚举与
/// [`MpFormatConfig::with_variant_repr`] 保留为兼容入口，三种取值分别映射到
/// `{Array2, Tagged, Null}` / `{Array2, Name, Null}` / `{Array2, IndexMin, Null}`。
///
/// 以 `Kind::Num(42)` 为例：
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
/// use mp_denco::message::{MpEnumIdentity, MpFormatConfig, MpVariantRepr};
///
/// // 默认配置保持固定宽度 tag（既有 wire 不变）。
/// // The default config keeps fixed-width tags (existing wire unchanged).
/// let tagged = MpFormatConfig::map_tag_default();
/// assert_eq!(tagged.enum_repr.identity, MpEnumIdentity::Tagged);
///
/// // 兼容 preset 切换为名字型 variant。
/// // The compat presets switch to name-based variants.
/// let array = MpFormatConfig::array_compat();
/// assert_eq!(array.enum_repr.identity, MpEnumIdentity::Name);
/// assert_eq!(
///     MpFormatConfig::array_default()
///         .with_variant_repr(MpVariantRepr::IndexMin)
///         .enum_repr,
///     mp_denco::message::MpEnumRepr::index_min()
/// );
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

/// MP enum 外层包裹维度（正交维度 A）。
///
/// payload 携带的 variant 使用本维度选择「标识 + payload 如何成组」；unit variant
/// 的最终形状还受 [`MpEnumRepr::unit`] 影响（第三维度）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpEnumWrap {
    /// `[identifier, payload]` 二元数组（denco 现状 `NameArray`/`IndexMin` 同形）。
    Array2,
    /// `{identifier: payload}` 单 entry map（rmp-serde 带 payload variant 的形状）。
    Map1,
    /// 裸标识，payload 直接跟随（C3 流式形状）。
    ///
    /// # 适用边界
    ///
    /// 该形状的 payload variant 在 wire 上是「标识值 + payload 值」两个 MP
    /// 值，**不是单个自定界值**，因此只适合 denco 自身、或按 schema 分两段
    /// 读（先读标识再读 payload）的对端。与按「一个完整值」跳读的配置互斥：
    ///
    /// * 父 struct 使用 `UnknownPolicy::Skip`（未知字段）或
    ///   `DuplicatePolicy::{First,Last}`（重复字段）时，`SkipValue` 只跳过
    ///   标识一个 MP 值，payload 字节会被当成后续字段而错位（表现为显式
    ///   报错，不会静默产错值）；
    /// * unit variant 的脱出（[`MpUnitPayload::Bare`]）不受此限制，因为 unit
    ///   只会写标识这一个值。
    Bare,
    /// 解码时按首字节自动识别（编码时不允许，见
    /// [`MpEncodeKind::UnsupportedEnumAuto`](crate::MpEncodeKind::UnsupportedEnumAuto)）。
    Auto,
}

/// MP enum variant 标识维度（正交维度 B）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpEnumIdentity {
    /// 固定宽度整数 tag（`TAG_WIDTH` 决定 u16/u32；denco 原生，保持既有 wire）。
    Tagged,
    /// MP `str` variant 名。
    Name,
    /// 最小宽度整数索引（`#[denco(tag = N)]` 显式给出跨端索引）。
    IndexMin,
    /// 解码时按标识 token 自动识别 str/int；编码时不允许（报
    /// [`MpEncodeKind::UnsupportedEnumAuto`](crate::MpEncodeKind::UnsupportedEnumAuto)）。
    ///
    /// 整数路径读取「任意宽度整数」，因此同时兼容 `Tagged` 与 `IndexMin` 的
    /// 整数 wire（固定宽度只是最小宽度的一个特例）。
    Auto,
}

/// MP unit variant 的 payload 表示（第三维度）。
///
/// 该维度只影响 `VariantShape::Unit` 的 variant：带 payload 的 variant 由
/// [`MpEnumRepr::wrap`] 决定；unit variant 可以用本维度「脱出」包裹
/// （[`Bare`](Self::Bare)，即 rmp-serde 的 `"Unit"` 裸字符串），或留在包裹内用
/// 不同的空 payload 表达。
///
/// 因此 unit 形状是**条件形状**而不是包裹维度的简单乘积：同一 enum 内 unit
/// variant 与 payload variant 的包裹形状可以不同（rmp H 正是如此）。
///
/// # 解码宽容性
///
/// 本维度**只影响编码**。解码时 Wrapped 形状（`Array2` / `Map1`）接受
/// `nil`、空数组 `[]`、空 map `{}` 三种 unit payload，与这里 pin 的取值无关
/// （例如 pin 为 [`Null`](Self::Null) 时仍接受 `[]` 与 `{}`）；非空数组 /
/// 非空 map 报 `Token(InvalidTag)`。选择 [`Bare`](Self::Bare) 时，解码还额外
/// 接受「裸标识」头（rmp-serde 的 unit 形状），且 payload 类型为 unit 的
/// variant 可以从裸标识合成 payload。
///
/// 该宽容是为了读其它库/旧数据的 unit 约定（各语言对 unit 的 wire 表达不
/// 统一），不提供「按形状严格校验」的开关；JSON 格式侧只接受 `null`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpUnitPayload {
    /// 包裹内写 `nil`（`array2`/`map1` 的默认，denco 现状）。
    Null,
    /// 包裹内写空数组 `[]`（部分语言/C# `[Union]` 的 unit 约定）。
    EmptyArray,
    /// 包裹内写空 map `{}`。
    EmptyMap,
    /// 不写包裹：只写 variant 标识（rmp-serde 的 unit variant 形状）。
    Bare,
}

/// MP enum 表示的正交配置：包裹 × 标识 × unit 形状。
///
/// 三个维度彼此独立，组合出设计文档里的全部候选表示：
///
/// | 组合 | 形状（unit / payload） | 对应候选 |
/// | --- | --- | --- |
/// | `{Array2, Tagged, Null}` | `[u16, nil]` / `[u16, payload]` | denco 默认 `Tagged` |
/// | `{Array2, Name, Null}` | `["V", nil]` / `["V", payload]` | `NameArray` |
/// | `{Array2, IndexMin, Null}` | `[idx, nil]` / `[idx, payload]` | `IndexMin` |
/// | `{Map1, Name, Null}` | `{"V": nil}` / `{"V": payload}` | `NameMap` |
/// | `{Map1, Name, Bare}` | `"V"` / `{"V": payload}` | rmp-serde 默认（H） |
/// | `{Bare, Tagged, Bare}` | `u16` / `u16 + payload` | C3 流式 |
/// | `{Auto, Auto, Null}` | 按首字节识别（仅解码） | 兼容读旧数据/对端数据 |
///
/// 注意 `unit = Bare` 只对 `VariantShape::Unit` 生效：newtype payload 为 `()` 的
/// variant（`Variant(())`）仍视为「带 payload」，不会退化为裸标识（其 wire 仍
/// 是「包裹 + 空 payload」；解码侧在 unit = Bare 配置下可从裸标识宽容合成该
/// unit payload）。
///
/// 两条解码边界（编码不受影响）：
///
/// * unit 形状不做严格 pin：Wrapped 形状的 unit payload 宽容接受
///   `nil` / `[]` / `{}`，见 [`MpUnitPayload`] 的「解码宽容性」；
/// * `wrap = Bare` 的 payload variant 不是单个自定界值，不能与
///   `UnknownPolicy::Skip` / `DuplicatePolicy::{First,Last}` 的跳读同时使用，
///   见 [`MpEnumWrap::Bare`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MpEnumRepr {
    /// 外层包裹维度。
    pub wrap: MpEnumWrap,
    /// variant 标识维度。
    pub identity: MpEnumIdentity,
    /// unit variant 的 payload 表示。
    pub unit: MpUnitPayload,
}

impl MpEnumRepr {
    /// denco 默认表示：`[固定宽度 tag, payload]`，unit 写 `nil`。
    pub const fn tagged() -> Self {
        MpEnumRepr {
            wrap: MpEnumWrap::Array2,
            identity: MpEnumIdentity::Tagged,
            unit: MpUnitPayload::Null,
        }
    }

    /// `["Variant", payload]`，unit 写 `nil`（与 JSON 同构）。
    pub const fn name_array() -> Self {
        MpEnumRepr {
            wrap: MpEnumWrap::Array2,
            identity: MpEnumIdentity::Name,
            unit: MpUnitPayload::Null,
        }
    }

    /// `[最小宽度整数索引, payload]`，unit 写 `nil`。
    pub const fn index_min() -> Self {
        MpEnumRepr {
            wrap: MpEnumWrap::Array2,
            identity: MpEnumIdentity::IndexMin,
            unit: MpUnitPayload::Null,
        }
    }

    /// `{"Variant": payload}`，unit 写 `nil`（rmp-serde 的 C2 形状）。
    pub const fn name_map() -> Self {
        MpEnumRepr {
            wrap: MpEnumWrap::Map1,
            identity: MpEnumIdentity::Name,
            unit: MpUnitPayload::Null,
        }
    }

    /// rmp-serde 默认 enum 形状（H）：unit→`"Variant"`，带 payload→
    /// `{"Variant": payload}`。
    pub const fn external_name() -> Self {
        MpEnumRepr {
            wrap: MpEnumWrap::Map1,
            identity: MpEnumIdentity::Name,
            unit: MpUnitPayload::Bare,
        }
    }

    /// 解码自动识别：包裹/标识两维都 Auto（unit 形状按 wire 宽容识别）。
    ///
    /// unit 形状不参与探测：Wrapped 形状的 unit payload 宽容接受
    /// `nil` / `[]` / `{}`；裸标识按 `VariantName` / `VariantTag` 的标识
    /// token 归入 `wrap = Bare`。该配置只用于解码：编码侧遇到 `Auto` 报
    /// [`MpEncodeKind::UnsupportedEnumAuto`](crate::MpEncodeKind::UnsupportedEnumAuto)，
    /// 不会静默退化为默认表示。
    pub const fn auto() -> Self {
        MpEnumRepr {
            wrap: MpEnumWrap::Auto,
            identity: MpEnumIdentity::Auto,
            unit: MpUnitPayload::Null,
        }
    }
}

/// MP 格式级配置：struct 布局 + enum 三维表示 + 复合层消息语义配置。
///
/// # Examples
///
/// ```
/// use abs_denco::message::OptionRepr;
/// use mp_denco::message::{MpEnumIdentity, MpFormatConfig, MpVariantRepr};
///
/// // 组合既有配置与新的 enum 三维表示。
/// // Combine the existing config with the new 3D enum representation.
/// let config = MpFormatConfig::map_tag_default()
///     .with_option_repr(OptionRepr::Null)
///     .with_variant_repr(MpVariantRepr::NameArray);
/// assert_eq!(config.message.option_repr, OptionRepr::Null);
/// assert_eq!(config.enum_repr.identity, MpEnumIdentity::Name);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MpFormatConfig {
    /// struct 的 wire 布局。
    pub layout: MpStructLayout,
    /// 复合层消息语义配置（order/unknown/duplicate/option_repr）。
    pub message: MessageConfig,
    /// enum 的三维正交表示（包裹 × 标识 × unit 形状，默认
    /// [`MpEnumRepr::tagged`]）。
    ///
    /// 只影响 enum 的 variant 标识与包裹形状；`MapTag` 布局的字段 key 与
    /// `OptionRepr` 等语义策略不受影响。
    pub enum_repr: MpEnumRepr,
}

impl MpFormatConfig {
    /// 用 layout 与消息配置构造；enum 表示默认为 [`MpEnumRepr::tagged`]。
    ///
    /// 签名与既有版本保持一致（默认 wire 不变）；如需切换 enum 表示，用
    /// [`with_enum_repr`](Self::with_enum_repr) 或兼容的
    /// [`with_variant_repr`](Self::with_variant_repr)。
    pub const fn new(layout: MpStructLayout, message: MessageConfig) -> Self {
        MpFormatConfig {
            layout,
            message,
            enum_repr: MpEnumRepr::tagged(),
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

    /// 替换 `Option` 表示法，返回新配置（保留 enum 表示）。
    pub const fn with_option_repr(self, option_repr: OptionRepr) -> Self {
        let mut message = self.message;
        message.option_repr = option_repr;
        MpFormatConfig {
            layout: self.layout,
            message,
            enum_repr: self.enum_repr,
        }
    }

    /// 替换 enum 的三维正交表示，返回新配置。
    ///
    /// # Examples
    ///
    /// ```
    /// use mp_denco::message::{
    ///     MpEnumIdentity, MpEnumRepr, MpEnumWrap, MpFormatConfig, MpUnitPayload,
    /// };
    ///
    /// let config = MpFormatConfig::array_default()
    ///     .with_enum_repr(MpEnumRepr::external_name());
    /// assert_eq!(config.enum_repr.wrap, MpEnumWrap::Map1);
    /// assert_eq!(config.enum_repr.identity, MpEnumIdentity::Name);
    /// assert_eq!(config.enum_repr.unit, MpUnitPayload::Bare);
    ///
    /// // 部分 pin：包裹固定为 array2、标识轴用解码自动识别。
    /// // Partial pin: wrap fixed to array2 while the identity axis is
    /// // auto-detected on decode.
    /// let partial = MpFormatConfig::array_default().with_enum_repr(MpEnumRepr {
    ///     wrap: MpEnumWrap::Array2,
    ///     identity: MpEnumIdentity::Auto,
    ///     unit: MpUnitPayload::Null,
    /// });
    /// assert_eq!(partial.enum_repr.wrap, MpEnumWrap::Array2);
    /// assert_eq!(partial.enum_repr.identity, MpEnumIdentity::Auto);
    /// ```
    pub const fn with_enum_repr(self, enum_repr: MpEnumRepr) -> Self {
        MpFormatConfig {
            layout: self.layout,
            message: self.message,
            enum_repr,
        }
    }

    /// 兼容 preset：按 [`MpVariantRepr`] 设置 enum 表示（`{Array2, *, Null}`）。
    ///
    /// 该入口只表达「标识轴」，包裹恒为 `Array2`、unit 恒为 `Null`；需要其它
    /// 组合时用 [`with_enum_repr`](Self::with_enum_repr)。variant 表示与 struct
    /// 布局正交：`IndexMin` 也可以配 `MapTag`。
    ///
    /// # Examples
    ///
    /// ```
    /// use mp_denco::message::{MpEnumIdentity, MpFormatConfig, MpVariantRepr};
    ///
    /// // 在任意既有配置上切换 variant 表示。
    /// // Switch the variant representation on any existing config.
    /// let config = MpFormatConfig::map_name_default()
    ///     .with_variant_repr(MpVariantRepr::IndexMin);
    /// assert_eq!(config.enum_repr.identity, MpEnumIdentity::IndexMin);
    /// assert_eq!(config.layout, MpFormatConfig::map_name_default().layout);
    /// ```
    pub const fn with_variant_repr(self, variant: MpVariantRepr) -> Self {
        self.with_enum_repr(enum_repr_for_variant_(variant))
    }

    /// 兼容 preset：`Array` 布局 + `OptionRepr::Null` + `NameArray` 标识。
    ///
    /// 对应主流库的「struct→array、None→nil、enum 名字」语义组合：
    /// rmp-serde `to_vec`、msgpack-cxx `MSGPACK_DEFINE`、C# `[Key(int)]`、
    /// Go array 编码等。对端需要按 `["Variant", payload]` 手写 enum 分派。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{OptionRepr, OrderPolicy};
    /// use mp_denco::message::{MpEnumIdentity, MpFormatConfig, MpStructLayout};
    ///
    /// // 兼容 preset 的完整形状。
    /// // Full shape of the compat preset.
    /// let config = MpFormatConfig::array_compat();
    /// assert_eq!(config.layout, MpStructLayout::Array);
    /// assert_eq!(config.enum_repr.identity, MpEnumIdentity::Name);
    /// assert_eq!(config.message.option_repr, OptionRepr::Null);
    /// assert_eq!(config.message.order, OrderPolicy::Fixed);
    /// ```
    pub const fn array_compat() -> Self {
        MpFormatConfig::array_default().with_variant_repr(MpVariantRepr::NameArray)
    }

    /// 兼容 preset：`MapName` 布局 + `OptionRepr::Null` + `NameArray` 标识。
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
    /// use mp_denco::message::{MpEnumIdentity, MpFormatConfig, MpStructLayout};
    ///
    /// // 兼容 preset 的完整形状。
    /// // Full shape of the compat preset.
    /// let config = MpFormatConfig::map_name_compat();
    /// assert_eq!(config.layout, MpStructLayout::MapName);
    /// assert_eq!(config.enum_repr.identity, MpEnumIdentity::Name);
    /// assert_eq!(config.message.option_repr, OptionRepr::Null);
    /// assert_eq!(config.message.order, OrderPolicy::Any);
    /// ```
    pub const fn map_name_compat() -> Self {
        MpFormatConfig::map_name_default()
            .with_option_repr(OptionRepr::Null)
            .with_variant_repr(MpVariantRepr::NameArray)
    }
}

/// 动态能力标记：MP 是自描述格式，`MpFormatConfig` 支持动态动作与
/// `Value` / `Recording` 解码。
///
/// 仅在 `dynamic` feature 下提供；产品机对 `NeedAny*` / `SourceSpan` 的支持
/// 无条件存在（不依赖本实现）。
#[cfg(feature = "dynamic")]
impl abs_denco::dynamic::DecodeAny for MpFormatConfig {}

/// 兼容 preset 的标识轴 → 三维表示映射（包裹恒 `Array2`、unit 恒 `Null`）。
const fn enum_repr_for_variant_(variant: MpVariantRepr) -> MpEnumRepr {
    match variant {
        MpVariantRepr::Tagged => MpEnumRepr::tagged(),
        MpVariantRepr::NameArray => MpEnumRepr::name_array(),
        MpVariantRepr::IndexMin => MpEnumRepr::index_min(),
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

    use super::{
        MpEnumIdentity, MpEnumRepr, MpEnumWrap, MpFormatConfig, MpStructLayout, MpUnitPayload,
        MpVariantRepr,
    };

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
        assert_eq!(map_tag.enum_repr, MpEnumRepr::tagged());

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
        assert_eq!(null.enum_repr, MpEnumRepr::tagged());
    }

    /// 验证 enum 三维表示的默认值、替换与兼容 preset 映射。
    /// Verify the default 3D enum representation, its replacement and the compat
    /// preset mapping.
    ///
    /// - 目标 / Goal：`new`/三种默认构造都默认 `MpEnumRepr::tagged()`（既有 wire
    ///   不变）；`with_enum_repr` 设置任意三维组合；`with_variant_repr` 映射为
    ///   `{Array2, *, Null}`；`array_compat`/`map_name_compat` 映射 `name_array`；
    ///   `with_option_repr` 不重置 enum 表示。
    ///   / Defaults use `MpEnumRepr::tagged()` (existing wire unchanged);
    ///   `with_enum_repr` sets any 3D combination; `with_variant_repr` maps to
    ///   `{Array2, *, Null}`; the compat presets map to `name_array`;
    ///   `with_option_repr` keeps the enum representation.
    /// - 手段 / Method：逐构造配置并断言 enum_repr/layout/message 字段。
    ///   / Build each config and assert its enum_repr/layout/message fields.
    /// - 判定 / Criteria：默认全是 `tagged()`；替换后其它字段不变；preset 的
    ///   enum_repr/option_repr/order 符合文档。
    ///   / Defaults are all `tagged()`; replacement keeps other fields; preset
    ///   enum_repr/option_repr/order match the documentation.
    #[test]
    fn enum_repr_config_() {
        assert_eq!(
            MpFormatConfig::map_tag_default().enum_repr,
            MpEnumRepr::tagged()
        );
        assert_eq!(
            MpFormatConfig::map_name_default().enum_repr,
            MpEnumRepr::tagged()
        );
        assert_eq!(
            MpFormatConfig::array_default().enum_repr,
            MpEnumRepr::tagged()
        );

        let index_min = MpFormatConfig::array_default().with_variant_repr(MpVariantRepr::IndexMin);
        assert_eq!(index_min.enum_repr, MpEnumRepr::index_min());
        assert_eq!(index_min.layout, MpStructLayout::Array);
        assert_eq!(index_min.message.option_repr, OptionRepr::Null);

        let array_compat = MpFormatConfig::array_compat();
        assert_eq!(array_compat.layout, MpStructLayout::Array);
        assert_eq!(array_compat.message.option_repr, OptionRepr::Null);
        assert_eq!(array_compat.message.order, OrderPolicy::Fixed);
        assert_eq!(array_compat.enum_repr, MpEnumRepr::name_array());

        let map_name_compat = MpFormatConfig::map_name_compat();
        assert_eq!(map_name_compat.layout, MpStructLayout::MapName);
        assert_eq!(map_name_compat.message.option_repr, OptionRepr::Null);
        assert_eq!(map_name_compat.message.order, OrderPolicy::Any);
        assert_eq!(map_name_compat.enum_repr, MpEnumRepr::name_array());

        // `with_option_repr` 不应把 enum 表示重置回默认值。
        // `with_option_repr` must not reset the enum representation.
        let roundtrip = MpFormatConfig::array_compat().with_option_repr(OptionRepr::Absent);
        assert_eq!(roundtrip.enum_repr, MpEnumRepr::name_array());
        assert_eq!(roundtrip.message.option_repr, OptionRepr::Absent);
    }

    /// 验证 `with_enum_repr` 可设置三维任意组合且与 preset 构造器一致。
    /// Verify `with_enum_repr` sets arbitrary 3D combinations and matches the
    /// preset constructors.
    ///
    /// - 目标 / Goal：六个 preset（tagged/name_array/index_min/name_map/
    ///   external_name/auto）各自的三维取值符合文档；`with_enum_repr` 可表达
    ///   任意组合（含只把 unit 改为 `Bare` 的条件形状）。
    ///   / The six presets (tagged/name_array/index_min/name_map/external_name/
    ///   auto) match the documented 3D values; `with_enum_repr` expresses any
    ///   combination, including a unit-only `Bare` conditional shape.
    /// - 手段 / Method：构造六个 preset 与一个自定义组合，逐字段断言。
    ///   / Build the six presets and one custom combination and assert each
    ///   field.
    /// - 判定 / Criteria：preset 字段与文档一致；自定义组合保持传入值。
    ///   / Preset fields match the documentation; the custom combination keeps
    ///   the passed values.
    #[test]
    fn enum_repr_presets_() {
        let tagged = MpEnumRepr::tagged();
        assert_eq!(tagged.wrap, MpEnumWrap::Array2);
        assert_eq!(tagged.identity, MpEnumIdentity::Tagged);
        assert_eq!(tagged.unit, MpUnitPayload::Null);

        let name_array = MpEnumRepr::name_array();
        assert_eq!(name_array.wrap, MpEnumWrap::Array2);
        assert_eq!(name_array.identity, MpEnumIdentity::Name);
        assert_eq!(name_array.unit, MpUnitPayload::Null);

        let index_min = MpEnumRepr::index_min();
        assert_eq!(index_min.wrap, MpEnumWrap::Array2);
        assert_eq!(index_min.identity, MpEnumIdentity::IndexMin);
        assert_eq!(index_min.unit, MpUnitPayload::Null);

        let name_map = MpEnumRepr::name_map();
        assert_eq!(name_map.wrap, MpEnumWrap::Map1);
        assert_eq!(name_map.identity, MpEnumIdentity::Name);
        assert_eq!(name_map.unit, MpUnitPayload::Null);

        let external = MpEnumRepr::external_name();
        assert_eq!(external.wrap, MpEnumWrap::Map1);
        assert_eq!(external.identity, MpEnumIdentity::Name);
        assert_eq!(external.unit, MpUnitPayload::Bare);

        let auto = MpEnumRepr::auto();
        assert_eq!(auto.wrap, MpEnumWrap::Auto);
        assert_eq!(auto.identity, MpEnumIdentity::Auto);
        assert_eq!(auto.unit, MpUnitPayload::Null);

        // 自定义：只把 unit 改成空数组（条件形状）。
        let custom = MpFormatConfig::array_compat().with_enum_repr(MpEnumRepr {
            wrap: MpEnumWrap::Array2,
            identity: MpEnumIdentity::Name,
            unit: MpUnitPayload::EmptyArray,
        });
        assert_eq!(custom.enum_repr.unit, MpUnitPayload::EmptyArray);
        assert_eq!(custom.enum_repr.identity, MpEnumIdentity::Name);
        assert_eq!(custom.layout, MpStructLayout::Array);
    }
}
