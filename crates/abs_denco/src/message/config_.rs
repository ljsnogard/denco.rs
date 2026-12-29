//! 复合层消息语义配置。
//!
//! 格式级配置（layout / count / allow_empty / holes 等）留在各 format crate 的
//! `Ctx` 里；本模块只放与格式无关的消息语义策略。默认值由 format crate 给出
//! （例如 JSON 用 `Any` + `Absent`，MP Array 布局用 `Fixed` + `Null`），复合层
//! 不猜格式。
//!
//! 四个策略均已实现，并有 JSON / MP 产品机回归覆盖：字段顺序
//! `Any` / `Fixed`，未知字段 `Error` / `Skip`，重复字段 `Error` / `First` /
//! `Last`，`Option` 表示 `Absent` / `Null`。格式 crate 若不支持某个组合，应在
//! 配置/构造处显式拒绝，不静默降级。

/// struct 字段顺序策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderPolicy {
    /// 字段允许任意顺序（JSON 对象、MP Map 布局）。
    Any,
    /// 字段必须按声明顺序出现（MP Array 布局）。
    Fixed,
}

/// 未知字段策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownPolicy {
    /// 未知字段报 `TrMessageError::UnknownField`。
    Error,
    /// 跳过未知字段：parser 返回 [`DecodeAction::SkipValue`](crate::message::DecodeAction::SkipValue)，由 token 层跨
    /// feed 跳过恰好一个完整值（JSON 与 MP 产品机均已实现）。
    ///
    /// 注意：非自定界的复合 wire 不能用「一次跳一个值」安全跳过——例如 MP 的
    /// `MpEnumWrap::Bare` payload variant 在 wire 上是「标识 + payload」两个
    /// 值，`Skip` 只会跳掉标识。此类配置组合应由格式 crate 的文档约定避免。
    Skip,
}

/// 重复字段策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuplicatePolicy {
    /// 重复字段报 `TrMessageError::DuplicateField`。
    Error,
    /// 保留第一次出现的值：后续重复值由 `SkipValue` 跳过。
    First,
    /// 保留最后一次出现的值：后者覆盖前值。
    Last,
}

/// `Option<T>` 字段的 wire 表示法。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionRepr {
    /// `None` 时省略字段（JSON 常见）。
    Absent,
    /// `None` 时写 null / nil（MP union、部分 JSON 场景）。
    Null,
}

/// 复合层消息语义配置。
///
/// 产品机把同一份配置交给 token 层（`option_repr`）与 parser（`order` /
/// `unknown` / `duplicate`）；默认值由 format crate 给出，复合层不猜格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageConfig {
    /// struct 字段顺序策略。
    pub order: OrderPolicy,
    /// 未知字段策略。
    pub unknown: UnknownPolicy,
    /// 重复字段策略。
    pub duplicate: DuplicatePolicy,
    /// `Option<T>` 字段的表示法。
    pub option_repr: OptionRepr,
}

/// 动态/回溯通道的缓冲预算（`dynamic` 能力使用，本身始终可用）。
///
/// 回溯适配器（`PickFirst` / `OneOrMany` / `DefaultOnError` / `VecSkipError`）与
/// `Recording` 捕获会把一个完整值按值缓冲。`max_buffer_bytes` 限制单次捕获的
/// 近似字节预算；超过时以 [`TrMessageError::limit_exceeded`] 报错。
///
/// 该预算不改变 typed 路径（typed 路径无整值缓冲）；默认值为 1 MiB，可通过
/// [`DecodeCtx::with_dynamic_budget`](crate::message::DecodeCtx::with_dynamic_budget)
/// 调整，`unlimited()` 表示不限制。
///
/// # Examples
///
/// ```
/// use abs_denco::message::DynamicBudget;
///
/// let default = DynamicBudget::default();
/// assert_eq!(default.max_buffer_bytes, 1usize << 20);
/// assert_eq!(DynamicBudget::unlimited().max_buffer_bytes, usize::MAX);
/// ```
///
/// [`TrMessageError::limit_exceeded`]: crate::message::TrMessageError::limit_exceeded
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DynamicBudget {
    /// 单次动态捕获允许缓冲的最大近似字节数。
    pub max_buffer_bytes: usize,
}

impl DynamicBudget {
    /// 显式指定缓冲上限。
    pub const fn new(max_buffer_bytes: usize) -> Self {
        DynamicBudget { max_buffer_bytes }
    }

    /// 不限制缓冲大小（调用方自行承担内存风险）。
    pub const fn unlimited() -> Self {
        DynamicBudget {
            max_buffer_bytes: usize::MAX,
        }
    }
}

impl Default for DynamicBudget {
    fn default() -> Self {
        DynamicBudget {
            max_buffer_bytes: 1usize << 20,
        }
    }
}

#[cfg(test)]
mod tests_ {
    use super::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy};

    /// 验证 `MessageConfig` 的显式构造与字段访问。
    /// Verify explicit construction and field access of `MessageConfig`.
    ///
    /// - 目标 / Goal：四个策略字段可以按 format crate 的默认组合显式构造。
    ///   / The four policy fields can be constructed explicitly with the defaults
    ///   a format crate would pick.
    /// - 手段 / Method：用 JSON 侧默认组合（Any/Error/Error/Absent）构造并读取字段。
    ///   / Construct with the JSON-side defaults and read the fields back.
    /// - 判定 / Criteria：读取到的字段等于构造时给出的值；`Copy` 后仍相等。
    ///   / The fields equal the constructed values, and the copied config is equal.
    #[test]
    fn message_config_construct_() {
        let config = MessageConfig {
            order: OrderPolicy::Any,
            unknown: UnknownPolicy::Error,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Absent,
        };
        assert_eq!(config.order, OrderPolicy::Any);
        assert_eq!(config.unknown, UnknownPolicy::Error);
        assert_eq!(config.duplicate, DuplicatePolicy::Error);
        assert_eq!(config.option_repr, OptionRepr::Absent);
        let copied = config;
        assert_eq!(copied, config);
    }

    /// 验证 MP Array 布局的默认组合（Fixed/Error/Error/Null）。
    /// Verify the MP array-layout default combination (Fixed/Error/Error/Null).
    ///
    /// - 目标 / Goal：固定顺序 + null 表示法可以组合。
    ///   / Fixed ordering + null repr can be combined.
    /// - 手段 / Method：构造配置并比较整体相等。
    ///   / Construct the config and compare whole values.
    /// - 判定 / Criteria：与同字段构造的配置相等。
    ///   / It equals another config built with the same fields.
    #[test]
    fn message_config_fixed_null_() {
        let config = MessageConfig {
            order: OrderPolicy::Fixed,
            unknown: UnknownPolicy::Error,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Null,
        };
        let same = MessageConfig {
            order: OrderPolicy::Fixed,
            unknown: UnknownPolicy::Error,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Null,
        };
        assert_eq!(config, same);
    }
}
