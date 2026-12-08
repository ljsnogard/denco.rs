//! demo 的用户模型：canonical `Record`（JSON / MP struct）与 `Batch`（MP enum 四形态）。
//!
//! 字段与 `.tmp/interop-lab/fixtures/canonical.json` 完全一致（`tags` 是字符串数组、
//! `note` 是 `Option<String>`），因此同一份语义值可以复用 interop-lab 的文件矩阵
//! （`run-all.sh --matrix interop-lab`）。字符串使用 `std::string::String`（derive
//! 对无 allocator 实参的 `String` 走 `Into::into`），demo 不需要声明 allocator 参数。
//!
//! User model of the demo: the canonical `Record` (JSON / MP struct) and `Batch`
//! (the four MP enum shapes). The fields mirror `interop-lab`'s canonical fixture
//! exactly so the same semantic value can be reused by the optional file matrix.

use denco_macro::{Decode, Encode};

/// canonical 嵌套结构：语言标识与权重。
/// Canonical nested struct: language tag and weight.
#[derive(Clone, Debug, PartialEq, Encode, Decode)]
pub(crate) struct Meta {
    /// 语言标识（如 `"zh"`）。
    /// Language tag (e.g. `"zh"`).
    pub lang: String,
    /// 权重。
    /// Weight.
    pub weight: u64,
}

/// canonical 记录：JSON 与 MP struct 两类 case 共用的用户模型。
///
/// 编码/解码一律通过 derive 生成的 `TrEncode::encoder_with_ctx` /
/// `TrDecode::decoder_with_ctx` 入口，由格式 wrapper 持有所需状态，demo 不手写
/// token 层。
///
/// Canonical record shared by the JSON and MP-struct cases. Encoding/decoding
/// always goes through the derive-generated `encoder_with_ctx` /
/// `decoder_with_ctx` entry points wrapped by the format crates.
#[derive(Clone, Debug, PartialEq, Encode, Decode)]
pub(crate) struct Record {
    /// 记录 id。
    /// Record id.
    pub id: u64,
    /// 名称。
    /// Name.
    pub name: String,
    /// 是否激活。
    /// Whether the record is active.
    pub active: bool,
    /// 分数。
    /// Score.
    pub score: f64,
    /// 标签列表。
    /// Tag list.
    pub tags: Vec<String>,
    /// 嵌套元信息。
    /// Nested metadata.
    pub meta: Meta,
    /// 备注；`OptionRepr::Null` 下写成 `null`。
    /// Note; written as `null` under `OptionRepr::Null`.
    pub note: Option<String>,
}

/// MP enum 的四种 variant 形态：unit / newtype / tuple / struct。
/// The four MP enum variant shapes: unit / newtype / tuple / struct.
///
/// `#[denco(tag = N)]` 供 `MpEnumRepr::index_min()` 等需要跨端整数索引的表示使用；
/// H（`external_name()`）只用到 variant 名，tag 值不影响 wire。
/// The `tag` values are used by representations that need a shared integer index
/// (e.g. `MpEnumRepr::index_min()`); H (`external_name()`) only uses the names.
#[derive(Clone, Debug, PartialEq, Encode, Decode)]
pub(crate) enum Kind {
    /// unit variant。
    /// Unit variant.
    #[denco(tag = 0)]
    Unit,
    /// newtype variant（标量 payload）。
    /// Newtype variant (scalar payload).
    #[denco(tag = 1)]
    Num(u64),
    /// tuple variant（定长数组 payload）。
    /// Tuple variant (fixed-length array payload).
    #[denco(tag = 2)]
    Pair(u64, bool),
    /// struct variant（struct 容器 payload）。
    /// Struct variant (struct-container payload).
    #[denco(tag = 3)]
    Named {
        /// variant 内的 id。
        /// Id inside the variant.
        id: u64,
        /// variant 内的标签列表。
        /// Tags inside the variant.
        tags: Vec<u64>,
    },
}

/// MP enum case 的外层批容器：`MapName` 布局 struct 内嵌 `Vec<Kind>`。
/// Outer batch container of the MP-enum case: a `Vec<Kind>` inside a
/// `MapName`-layout struct.
#[derive(Clone, Debug, PartialEq, Encode, Decode)]
pub(crate) struct Batch {
    /// 批次 id。
    /// Batch id.
    pub id: u64,
    /// 四个 variant 组成的序列。
    /// The sequence holding the four variants.
    pub kinds: Vec<Kind>,
}

/// 构造 canonical `Record` 样例（与 interop-lab 的 `canonical.json` 同一语义值）。
/// Build the canonical `Record` sample (same semantic value as interop-lab's
/// `canonical.json`).
pub(crate) fn record_sample_() -> Record {
    Record {
        id: 42u64,
        name: "denco 互操作".to_string(),
        active: true,
        score: 3.5f64,
        tags: vec![
            "rust".to_string(),
            "json".to_string(),
            "msgpack".to_string(),
        ],
        meta: Meta {
            lang: "zh".to_string(),
            weight: 7u64,
        },
        note: None,
    }
}

/// 构造 MP enum 样例（unit / newtype / tuple / struct 四形态各一条）。
/// Build the MP-enum sample: one instance of each of the four variant shapes.
pub(crate) fn batch_sample_() -> Batch {
    Batch {
        id: 42u64,
        kinds: vec![
            Kind::Unit,
            Kind::Num(7u64),
            Kind::Pair(1u64, true),
            Kind::Named {
                id: 7u64,
                tags: vec![1u64, 2u64],
            },
        ],
    }
}
