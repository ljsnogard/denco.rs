//! case 表与 denco 配置的唯一映射。
//!
//! 所有 denco 侧格式配置都只在这里构造：其它模块（`protocol` 与各 bin）不允许
//! 自行拼 `JsonFormatConfig` / `MpFormatConfig`，避免同一 case 在编码与解码两侧
//! 使用不一致的配置。
//!
//! Single source of truth mapping each demo case to its denco format config. No
//! other module builds `JsonFormatConfig` / `MpFormatConfig` directly, so encode
//! and decode always agree on the same configuration.

// case 配置映射只在 `driver` feature 下编译（`protocol` 是唯一使用者），默认
// 构建不引入格式 crate 的配置类型，避免 dead_code 警告。
// The case→config mapping is compiled under the `driver` feature only.
#[cfg(feature = "driver")]
use abs_denco::message::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy};
#[cfg(feature = "driver")]
use json_denco::message::JsonFormatConfig;
#[cfg(feature = "driver")]
use mp_denco::message::{MpEnumRepr, MpFormatConfig};

/// demo case 标识（命令行 `--case <id>` 的取值）。
/// Demo case id (the value of the `--case <id>` CLI flag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    /// JSON object + canonical `Record`，`OptionRepr::Null`（`None` 写 `null`）。
    /// JSON object + canonical `Record` with `OptionRepr::Null`.
    JsonNull,
    /// MP struct 的 `Array` 布局（对齐 `rmp_serde::to_vec`）。
    /// MP struct in `Array` layout (aligned with `rmp_serde::to_vec`).
    MpArray,
    /// MP struct 的 `MapName` 布局（对齐 `rmp_serde::to_vec_named`）。
    /// MP struct in `MapName` layout (aligned with `rmp_serde::to_vec_named`).
    MpMapName,
    /// MP enum H：`MapName` 外层 + `external_name()`（rmp-serde 零配置外部标签）。
    /// MP enum H: `MapName` outer struct + `external_name()` (rmp-serde's default
    /// externally-tagged enum).
    MpEnumH,
}

impl Case {
    /// 所有 case，按 `run-all.sh` 的展示顺序排列。
    /// All cases in the display order used by `run-all.sh`.
    pub(crate) const ALL_: [Case; 4] = [
        Case::JsonNull,
        Case::MpMapName,
        Case::MpArray,
        Case::MpEnumH,
    ];

    /// case 的稳定字符串 id（同时是命令行取值与证据目录名）。
    /// Stable string id of the case (CLI value and evidence directory name).
    pub fn id(self) -> &'static str {
        match self {
            Case::JsonNull => "json-null",
            Case::MpArray => "mp-array",
            Case::MpMapName => "mp-mapname",
            Case::MpEnumH => "mp-enum-h",
        }
    }

    /// 从命令行字符串解析 case。
    /// Parse a case from a CLI string.
    pub fn from_id(text: &str) -> Option<Case> {
        Case::ALL_.iter().copied().find(|case| case.id() == text)
    }

    /// 该 case 是否使用 JSON 格式（否则使用 MP）。
    /// Whether this case uses the JSON format (MP otherwise).
    pub(crate) fn is_json_(self) -> bool {
        matches!(self, Case::JsonNull)
    }
}

/// demo 侧格式配置：JSON 或 MP 二选一。
/// Demo-side format config: either JSON or MP.
#[cfg(feature = "driver")]
pub(crate) enum DencoConfig {
    /// JSON 格式级配置。
    /// JSON format-level config.
    Json(JsonFormatConfig),
    /// MP 格式级配置。
    /// MP format-level config.
    Mp(MpFormatConfig),
}

/// case → 配置的唯一映射（编码与解码共用同一份配置）。
/// The single case → config mapping shared by encode and decode.
#[cfg(feature = "driver")]
pub(crate) fn config_for_(case: Case) -> DencoConfig {
    match case {
        // JSON：任意字段顺序、未知/重复报错；`Option` 用 `null` 占位，
        // 对齐 serde_json / Go / C# / Java / TS 的默认 `None → null`。
        Case::JsonNull => DencoConfig::Json(JsonFormatConfig::new(MessageConfig {
            order: OrderPolicy::Any,
            unknown: UnknownPolicy::Error,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Null,
        })),
        // MP struct MapName：对齐 `rmp_serde::to_vec_named`（map + str key）。
        Case::MpMapName => {
            DencoConfig::Mp(MpFormatConfig::map_name_default().with_option_repr(OptionRepr::Null))
        }
        // MP struct Array：`array_default()` 默认即 `OptionRepr::Null`，
        // 对齐 `rmp_serde::to_vec`（位置数组 + None → nil）。
        Case::MpArray => DencoConfig::Mp(MpFormatConfig::array_default()),
        // MP enum H：MapName 外层 struct + H（unit → 裸名，payload → 单 entry map）。
        Case::MpEnumH => DencoConfig::Mp(
            MpFormatConfig::map_name_default()
                .with_option_repr(OptionRepr::Null)
                .with_enum_repr(MpEnumRepr::external_name()),
        ),
    }
}

/// 对端种类（决定命令行名、对端格式与字节级判据）。
/// Peer kind (CLI name, peer format, and the byte-level expectation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Peer {
    /// Rust `serde_json` 对端。
    /// Rust `serde_json` peer.
    SerdeJson,
    /// Rust `rmp-serde` 对端。
    /// Rust `rmp-serde` peer.
    RmpSerde,
}

impl Peer {
    /// 对端的稳定字符串 id（证据文件名与报告用）。
    /// Stable peer id (used in evidence file names and reports).
    pub(crate) fn id_(self) -> &'static str {
        match self {
            Peer::SerdeJson => "serde_json",
            Peer::RmpSerde => "rmp_serde",
        }
    }
}

/// 该 (case, peer) 组合是否承诺**逐字节**一致。
///
/// * `rmp-serde` 与 denco 在 MP struct（Array / MapName）与 MP enum H 上 wire
///   一致，`run-all.sh` 会用 `cmp` 检查「对端请求字节 == denco 响应字节」；
/// * JSON 只承诺**语义**互解（转义、浮点文本、键序不保证一致），不做字节比较；
/// * 其它对端（如 Go 的定宽整数）只承诺语义，见 `docs/MATRIX.md`。
///
/// Whether this (case, peer) pair promises **byte** equality.
pub(crate) fn byte_equal_required_(case: Case, peer: Peer) -> bool {
    // Rust 两个对端共用同一条语言档案；具体“哪些 case 字节一致”在
    // `compat.rs` 的 Rust profile 里，避免 bash / Rust 两套判据漂移。
    match peer {
        Peer::SerdeJson | Peer::RmpSerde => {
            crate::compat::byte_equal_required_(case, crate::compat::PeerLang::Rust)
        }
    }
}

#[cfg(all(test, feature = "driver"))]
mod tests_ {
    // demo 的 lib target 设置了 `test = false`，因此本模块不会被
    // `cargo test --workspace` 收集；这里仅保留最小自检，便于单独跑。
    // The demo lib target sets `test = false`, so this module is not collected by
    // `cargo test --workspace`; it is kept for standalone checks only.

    use super::{Case, DencoConfig, Peer, byte_equal_required_, config_for_};

    /// 验证 case id 往返与 JSON 判据。
    /// Verify case-id round trips and the JSON verdict.
    ///
    /// - 目标 / Goal：`id_`/`from_id_` 互逆；JSON case 不要求字节一致。
    /// - 手段 / Method：遍历全部 case 做字符串往返，并检查判据表。
    /// - 判定 / Criteria：往返相等；`json-null` 对两个 Rust 对端都是语义判据。
    #[test]
    fn case_id_roundtrip_() {
        for case in Case::ALL_ {
            assert_eq!(Case::from_id(case.id()), Some(case));
            assert_eq!(case.is_json_(), case == Case::JsonNull);
        }
        assert!(!byte_equal_required_(Case::JsonNull, Peer::SerdeJson));
        assert!(!byte_equal_required_(Case::JsonNull, Peer::RmpSerde));
        for case in [Case::MpArray, Case::MpMapName, Case::MpEnumH] {
            assert!(byte_equal_required_(case, Peer::RmpSerde));
            assert!(matches!(config_for_(case), DencoConfig::Mp(_)));
        }
    }
}
