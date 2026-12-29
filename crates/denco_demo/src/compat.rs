//! 多语言兼容档案（Rust 侧唯一语言/判据表）。
//!
//! 本模块回答「denco 要给某个语言 peer 什么配置、承诺到什么程度」，但**不**复制
//! 格式配置本身：JSON / MP 的配置仍由 [`crate::config`] 的 case 映射唯一决定。
//! 语言只影响：
//!
//! - peer 的源码目录与构建工具链；
//! - 该语言默认库的整数/JSON 边界；
//! - 哪些 case 只承诺语义、哪些承诺字节级；
//! - 构建/运行提示（供 `run-all.sh` 与文档使用）。
//!
//! 这样避免「每个语言各写一份 denco 配置」造成编码/解码两侧配置漂移；语言差异
//! 只存在于对端代码，不存在于 denco 的 wire 配置。
//!
//! Rust-side compatibility profiles for the demo's language peers. Format
//! configuration stays a single source of truth in [`crate::config`]; language
//! profiles only describe peer layout, toolchain, integer boundaries and verdicts.

use crate::config::Case;

/// demo 支持的对端语言。
///
/// `Rust` 用来描述 crate 内的 `serde_json` / `rmp-serde` 对端；其余语言的源码
/// 放在 `crates/denco_demo/peers/<id>/`（目标布局，后续阶段落地）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerLang {
    /// Rust：crate 内 `serde_json` / `rmp-serde` 对端。
    Rust,
    /// Go：`encoding/json` + `vmihailenco/msgpack v5`。
    Go,
    /// C++：`nlohmann/json` + `msgpack-cxx`。
    Cpp,
    /// C#：`System.Text.Json` / Newtonsoft.Json + MessagePack-CSharp。
    CSharp,
    /// Java：Jackson + msgpack-java。
    Java,
    /// TypeScript/Node：原生 `JSON` + `@msgpack/msgpack`。
    TypeScript,
    /// Python：标准库 `json` + `msgpack`。
    Python,
}

/// peer 的构建方式（`run-all.sh` / 各语言 README 共用的稳定标识）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerBuild {
    /// crate 内 Rust bin，使用 `cargo build -p denco_demo --bins --features driver`。
    CargoBins,
    /// Go module：`go build`。
    GoModule,
    /// C++：CMake 或直接 `g++`。
    CMake,
    /// .NET：`dotnet build` / `dotnet run`。
    DotNet,
    /// Java：Maven `mvn package`。
    Maven,
    /// TypeScript：`npm ci` + `npm run build`。
    Npm,
    /// Python：`python3 -m venv` + `pip install -r requirements.txt`。
    PythonVenv,
}

/// 该语言在仓库中的落地状态。
///
/// P6 之后七个语言全部是 [`PeerStatus::InRepo`]：Rust 在 crate 内，其余六种在
/// `crates/denco_demo/peers/<lang>/`。`LegacyGenerated` / `Planned` 保留为历史状态 id
/// （旧报告/工具可能仍解析它们），当前语言档案不再使用。
///
/// After P6 all seven languages are [`PeerStatus::InRepo`]. The two legacy
/// variants stay for backward-compatible report parsing only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerStatus {
    /// 源码已入库（`peers/<lang>/` 或 crate 内），并参与真实 UDS 协议矩阵。
    InRepo,
    /// 历史状态：旧 `gen-peers.sh` 生成到 `.tmp`（已删除该脚本）。
    LegacyGenerated,
    /// 历史状态：只有计划/外部文件矩阵，尚未成为协议 peer。
    Planned,
}

impl PeerStatus {
    /// 稳定的状态 id（TSV/报告用）。
    pub fn id_(self) -> &'static str {
        match self {
            PeerStatus::InRepo => "in-repo",
            PeerStatus::LegacyGenerated => "legacy-generated",
            PeerStatus::Planned => "planned",
        }
    }
}

/// 该语言默认库的整数 wire 边界。
///
/// denco 的 `u64` 解码只接受无符号 MP tag；对端若用有符号字段可能写 `0xd3`
/// （int64），只能语义互解或者需要适配。这里把差异显式记录，不靠“实测恰好相同”。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntPolicy {
    /// 无符号、最小宽度（denco / rmp-serde 的常见写法）。
    UnsignedMinimal,
    /// 无符号但定宽（Go 的 `uint64` 字段）。
    UnsignedFixed,
    /// 有符号字段（对端需显式改成无符号或接受只能语义互解）。
    SignedOnly,
    /// 只演示 JS 安全整数（`<= 2^53 - 1`），大 `u64` 不支持。
    SafeNumberOnly,
    /// 任意精度整数（Python），但 MP 仍受对端库整数宽度策略影响。
    ArbitraryInt,
    /// 由具体库/版本决定，必须在该语言 README 与 MATRIX 中逐条实测。
    VerifyPerLibrary,
}

/// 一个语言 peer 的完整兼容档案。
#[derive(Clone, Copy, Debug)]
pub struct LangProfile {
    /// 语言枚举。
    pub lang: PeerLang,
    /// 稳定的命令行/证据 id（`go`、`cpp`、`csharp`、`java`、`ts`、`python`）。
    pub id: &'static str,
    /// 源码目录（相对 `crates/denco_demo/`；后续阶段落地）。
    pub source_dir: &'static str,
    /// JSON 库（真实用户默认写法）。
    pub json_library: &'static str,
    /// MessagePack 库（真实用户默认写法）。
    pub mp_library: &'static str,
    /// 构建方式。
    pub build: PeerBuild,
    /// 仓库落地状态。
    pub status: PeerStatus,
    /// 该 peer 参与的全部 case（空表示尚未接入；不允许“看不见的 Python 校验”）。
    pub cases: &'static [Case],
    /// 承诺逐字节一致的 case；只允许 Rust rmp-serde 的 MP 组合。
    pub byte_equal: &'static [Case],
    /// 整数 wire 边界。
    pub int_policy: IntPolicy,
    /// 该语言的已知边界/适配说明（会显示在报告与 README）。
    pub notes: &'static str,
}

/// Rust `serde_json` / `rmp-serde` 对端。
pub const RUST: LangProfile = LangProfile {
    lang: PeerLang::Rust,
    id: "rust",
    source_dir: "src/bin",
    json_library: "serde_json",
    mp_library: "rmp-serde",
    build: PeerBuild::CargoBins,
    status: PeerStatus::InRepo,
    cases: &[
        Case::JsonNull,
        Case::MpMapName,
        Case::MpArray,
        Case::MpEnumH,
    ],
    byte_equal: &[Case::MpMapName, Case::MpArray, Case::MpEnumH],
    int_policy: IntPolicy::UnsignedMinimal,
    notes: "JSON 仅语义；MP struct/enum H 与 denco 逐字节一致（rmp-serde 默认）。",
};

/// Go peer。
pub const GO: LangProfile = LangProfile {
    lang: PeerLang::Go,
    id: "go",
    source_dir: "peers/go",
    json_library: "encoding/json",
    mp_library: "github.com/vmihailenco/msgpack/v5",
    build: PeerBuild::GoModule,
    status: PeerStatus::InRepo,
    cases: &[
        Case::JsonNull,
        Case::MpMapName,
        Case::MpArray,
        Case::MpEnumH,
    ],
    byte_equal: &[],
    int_policy: IntPolicy::UnsignedFixed,
    notes: "MP 字段必须用 uint64（int64 会写 0xd3，denco u64 只接受无符号 tag）；只承诺语义。",
};

/// C++ peer。
pub const CPP: LangProfile = LangProfile {
    lang: PeerLang::Cpp,
    id: "cpp",
    source_dir: "peers/cpp",
    json_library: "nlohmann/json",
    mp_library: "msgpack-cxx",
    build: PeerBuild::CMake,
    status: PeerStatus::InRepo,
    cases: &[
        Case::JsonNull,
        Case::MpMapName,
        Case::MpArray,
        Case::MpEnumH,
    ],
    byte_equal: &[],
    int_policy: IntPolicy::VerifyPerLibrary,
    notes: "JSON 对象 key 可能排序；MP map/array 与 enum H 需按 msgpack-cxx 显式写法；只承诺语义。",
};

/// C# peer。
pub const CSHARP: LangProfile = LangProfile {
    lang: PeerLang::CSharp,
    id: "csharp",
    source_dir: "peers/csharp",
    json_library: "System.Text.Json / Newtonsoft.Json",
    mp_library: "MessagePack-CSharp",
    build: PeerBuild::DotNet,
    status: PeerStatus::InRepo,
    // P5：`peers/csharp/` 协议 peer 已入库（System.Text.Json + MessagePack-CSharp），
    // 四个 case 实测通过。
    cases: &[
        Case::JsonNull,
        Case::MpMapName,
        Case::MpArray,
        Case::MpEnumH,
    ],
    byte_equal: &[],
    int_policy: IntPolicy::VerifyPerLibrary,
    notes: "JSON 属性名需显式映射为小写；MP 的 Map/Array 由 Key 形状决定；只承诺语义。",
};

/// Java peer。
pub const JAVA: LangProfile = LangProfile {
    lang: PeerLang::Java,
    id: "java",
    source_dir: "peers/java",
    json_library: "Jackson databind",
    mp_library: "msgpack-java (msgpack-core)",
    build: PeerBuild::Maven,
    status: PeerStatus::InRepo,
    // P5：`peers/java/` 协议 peer 已入库（Jackson + msgpack-core），四个 case 实测通过。
    cases: &[
        Case::JsonNull,
        Case::MpMapName,
        Case::MpArray,
        Case::MpEnumH,
    ],
    byte_equal: &[],
    int_policy: IntPolicy::VerifyPerLibrary,
    notes: "Jackson 默认未知字段报错；MP 用显式 MessagePacker 控制 map/array/H；只承诺语义。",
};

/// TypeScript/Node peer。
pub const TYPESCRIPT: LangProfile = LangProfile {
    lang: PeerLang::TypeScript,
    id: "ts",
    source_dir: "peers/typescript",
    json_library: "JSON (Node 原生)",
    mp_library: "@msgpack/msgpack",
    build: PeerBuild::Npm,
    status: PeerStatus::InRepo,
    cases: &[
        Case::JsonNull,
        Case::MpMapName,
        Case::MpArray,
        Case::MpEnumH,
    ],
    byte_equal: &[],
    int_policy: IntPolicy::SafeNumberOnly,
    notes: "只演示 <= 2^53-1 的安全整数；Uint8Array/Buffer、NaN/Inf 不进入 canonical 模型。",
};

/// Python peer。
pub const PYTHON: LangProfile = LangProfile {
    lang: PeerLang::Python,
    id: "python",
    source_dir: "peers/python",
    json_library: "json (stdlib)",
    mp_library: "msgpack",
    build: PeerBuild::PythonVenv,
    status: PeerStatus::InRepo,
    cases: &[
        Case::JsonNull,
        Case::MpMapName,
        Case::MpArray,
        Case::MpEnumH,
    ],
    byte_equal: &[],
    int_policy: IntPolicy::ArbitraryInt,
    notes: "json.dumps 的空白/ensure_ascii 只影响文本，语义判据；MP 整数宽度按 msgpack-python 实测。",
};

/// 全部语言档案（`run-all.sh --all-peers` 的 Rust 侧顺序）。
pub const LANG_PROFILES: &[LangProfile] = &[RUST, GO, CPP, CSHARP, JAVA, TYPESCRIPT, PYTHON];

/// 全部语言枚举。
pub const ALL_LANGS: &[PeerLang] = &[
    PeerLang::Rust,
    PeerLang::Go,
    PeerLang::Cpp,
    PeerLang::CSharp,
    PeerLang::Java,
    PeerLang::TypeScript,
    PeerLang::Python,
];

impl PeerBuild {
    /// 稳定的构建 id（TSV/报告用）。
    pub fn id_(self) -> &'static str {
        match self {
            PeerBuild::CargoBins => "cargo",
            PeerBuild::GoModule => "go",
            PeerBuild::CMake => "cmake",
            PeerBuild::DotNet => "dotnet",
            PeerBuild::Maven => "maven",
            PeerBuild::Npm => "npm",
            PeerBuild::PythonVenv => "python-venv",
        }
    }
}

impl IntPolicy {
    /// 稳定的整数策略 id（TSV/报告用）。
    pub fn id_(self) -> &'static str {
        match self {
            IntPolicy::UnsignedMinimal => "unsigned-minimal",
            IntPolicy::UnsignedFixed => "unsigned-fixed",
            IntPolicy::SignedOnly => "signed-only",
            IntPolicy::SafeNumberOnly => "safe-number-only",
            IntPolicy::ArbitraryInt => "arbitrary-int",
            IntPolicy::VerifyPerLibrary => "verify-per-library",
        }
    }
}

impl PeerLang {
    /// 稳定的对端 id。
    pub fn id_(self) -> &'static str {
        match self {
            PeerLang::Rust => "rust",
            PeerLang::Go => "go",
            PeerLang::Cpp => "cpp",
            PeerLang::CSharp => "csharp",
            PeerLang::Java => "java",
            PeerLang::TypeScript => "ts",
            PeerLang::Python => "python",
        }
    }

    /// 从命令行/报告 id 解析语言。
    pub fn from_id_(text: &str) -> Option<Self> {
        match text {
            "rust" => Some(PeerLang::Rust),
            "go" => Some(PeerLang::Go),
            "cpp" => Some(PeerLang::Cpp),
            "csharp" => Some(PeerLang::CSharp),
            "java" => Some(PeerLang::Java),
            "ts" => Some(PeerLang::TypeScript),
            "python" => Some(PeerLang::Python),
            _ => None,
        }
    }

    /// 该语言对应的档案。
    pub fn profile_(self) -> &'static LangProfile {
        match self {
            PeerLang::Rust => &RUST,
            PeerLang::Go => &GO,
            PeerLang::Cpp => &CPP,
            PeerLang::CSharp => &CSHARP,
            PeerLang::Java => &JAVA,
            PeerLang::TypeScript => &TYPESCRIPT,
            PeerLang::Python => &PYTHON,
        }
    }
}

/// 按 id 取语言档案。
pub fn profile_for_(id: &str) -> Option<&'static LangProfile> {
    PeerLang::from_id_(id).map(PeerLang::profile_)
}

/// 该 (case, language) 组合是否承诺逐字节一致。
///
/// 与 `config.rs` 的 Rust peer 判据保持一致：只有 Rust `rmp-serde`
/// 的 MP 组合承诺字节级；JSON 与所有非 Rust peer 只承诺语义。
pub fn byte_equal_required_(case: Case, lang: PeerLang) -> bool {
    lang == PeerLang::Rust && !case.is_json_()
}

/// 该语言是否支持某个 case。
pub fn supports_case_(lang: PeerLang, case: Case) -> bool {
    let profile = lang.profile_();
    profile.status != PeerStatus::Planned && profile.cases.contains(&case)
}
