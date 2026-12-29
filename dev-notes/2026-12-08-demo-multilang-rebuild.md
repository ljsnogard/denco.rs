# denco_demo 重写计划：显式多语言 peer（含 Python）

> **状态：已完成（2026-12-08）——P0–P6 全部落地**；全量证据
> `20261208-220433-1824321`（七语言 × 四驱动 × 4 case：PASS=118 FAIL=0 SKIP=1）。
>
> 本文件按用户要求先落 dev-notes；它不是最终设计定稿。落地过程中涉及公共 API/
> 仓库布局的取舍，仍应在对应 issue 或本文件后续更新中确认。
>
> 目标不是“再加一个 Python 校验脚本”，而是把 **Go / C++ / C# / Java / TypeScript /
> Python** 的兼容程序都作为**可独立编译、可独立运行、入库可审查**的工程显式写出来。
> 用户应能直接用对应工具链构建并运行，而不是只能通过 `run-all.sh` 里 heredoc 生成
> 或 `.tmp/interop-lab` 的 Python 校验器“声称兼容”。

## 1. 现状与问题

当前 `denco_demo` 的能力（见 `crates/denco_demo/README.md`、`docs/MATRIX.md`）：

- Rust 侧有四种驱动（sync / buffex / tokio / compio）和两个 Rust serde 对端；
- 非 Rust 对端由 `scripts/gen-peers.sh` 用 heredoc 生成到 `denco/.tmp/demo-peers/`，
  源码**不入库**；
- C# / Java 只存在于 `.tmp/interop-lab`，通过 `scripts/prepare-interop.py` 的
  文件矩阵参与，**没有协议 peer**；
- Python 只作为 `interop-lab/verify.py` 的中立校验器存在，仓库里没有 Python peer；
- `--matrix interop-lab` 依赖仓库外的 `.tmp/interop-lab` 与 Python 脚本，结果不可
  仅靠仓库内容复现；
- 现有 Rust 侧仍大量使用旧入口 `denco_encoder` / `denco_decoder`；当前 denco 已有
  `TrEncode` / `TrDecode`（`encoder_with_ctx` / `decoder_with_ctx`）与
  `DecodeCtx`，demo 应迁移到当前版本。

问题归纳：

1. **不可审查**：Go/C++/TS 代码藏在 heredoc，C#/Java 藏在 `.tmp`，Python 只做校验；
   使用者无法直接打开工程、用 `go build` / `dotnet build` / `mvn package` /
   `npm run build` / `python` 构建运行。
2. **不可复现**：`.tmp/interop-lab` 不入库，矩阵结果依赖外部目录；“五语言兼容”
   的声明无法只靠仓库验证。
3. **不可扩展**：新增 Python、C#、Java 时只能继续往脚本里堆 heredoc。
4. **口径漂移**：`MATRIX.md` 的结果来自旧提交/旧驱动 API；当前 denco 版本需要
   重新跑证据并更新承诺边界。

## 2. 目标与非目标

### 目标

- 每个非 Rust 语言都有入库的独立工程：源码、依赖清单、构建说明、运行命令；
- 所有 peer 遵守同一 CLI / UDS 协议（见 `docs/PEER_PROTOCOL.md`），参与真实进程
  互操作，而不是文件校验；
- 新增 Python peer（stdlib `json` + `msgpack`）；
- 迁移到当前 denco API：`TrEncode` / `TrDecode` + `DecodeCtx` + 格式 wrapper；
- 重新生成 `MATRIX.md` 证据；只有实际跑过的组合才写 PASS；
- 删除 `gen-peers.sh` 的源码 heredoc、`prepare-interop.py` 与 `--matrix interop-lab`
  的仓库外依赖；
- 保持 `cargo build/test --workspace` 的默认基线不变（demo 的 `driver` 仍是非默认
  feature，外来语言工程不进入 Cargo workspace）。

### 非目标

- 不新增 denco 格式/动作/状态机；不改 wire；
- 不把 UDS 协议升级为多消息/流式（仍是一连接一条消息，EOF 为界）；
- 不支持 128 位整数、JSON bytes、时间/ext、NaN/Inf 等已知不兼容项；
- 不引入 `unsafe` 到 Rust demo 代码；
- 不在本阶段做跨平台（Windows）UDS 抽象；仍以 Linux UDS 为准。

## 3. 目标目录布局

```text
crates/denco_demo/
├── Cargo.toml                 # 保持 driver 非默认 feature；Rust peers 仍是 crate bin
├── peers/                     # 新增：入库的多语言工程（无 heredoc、无生成物）
│   ├── README.md              # 各语言构建/运行/证据约定
│   ├── go/                    # go.mod / go.sum / main.go
│   ├── cpp/                   # CMakeLists.txt / main.cpp
│   ├── csharp/                # PeerCsharp.csproj / Program.cs
│   ├── java/                  # pom.xml / src/main/java/.../PeerJava.java
│   ├── typescript/            # package.json / package-lock.json / tsconfig.json / src/peer.ts
│   └── python/                # requirements.txt / peer.py
├── src/
│   ├── compat.rs              # Rust 侧语言档案 + 判据（本文件给出代码）
│   ├── config.rs              # case → denco 配置的 SSOT（唯一配置来源）
│   ├── model.rs               # canonical Record / Batch / Kind
│   ├── protocol.rs            # demo 服务端：四驱动 × 解码 → 校验 → 编码
│   ├── peers.rs               # Rust serde peers（保留）
│   ├── cli.rs / transport.rs  # 共享 CLI / UDS
│   └── bin/                   # demo_* + peer_serde_json + peer_rmp_serde
├── scripts/
│   ├── build-peers.sh         # 构建入库 peer 工程；缺失工具链 SKIP、编译错误 FAIL
│   └── run-all.sh             # 统一编排（不再 gen-peers、不再 interop-lab）
├── docs/
│   ├── PEER_PROTOCOL.md       # 协议不变；更新对端目录/构建说明
│   └── MATRIX.md              # 重跑后的真实矩阵
└── fixtures/canonical.json    # canonical 语义值
```

Rust peer 仍放在 `src/bin/`（它们需要共享 `cli` / `transport`，没必要复制到
`peers/rust/`）；“非 Rust 语言显式工程”指 `peers/<lang>/`。

## 4. 语言 × 库 × 默认 wire × 判据

canonical 模型必须保持跨语言安全：

```rust
struct Record {
    id: u64,
    name: String,
    active: bool,
    score: f64,
    tags: Vec<String>,
    meta: Meta { lang: String, weight: u64 },
    note: Option<String>,
}

enum Kind { Unit, Num(u64), Pair(u64, bool), Named { id: u64, tags: Vec<u64> } }
struct Batch { id: u64, kinds: Vec<Kind> }
```

模型刻意避开：`Vec<u8>` / base64、u128/i128、Date/time/ext、NaN/Inf、超出 JS
安全整数的 `u64`。这些边界继续写在 `MATRIX.md` 的 UNSUPPORTED 表。

| 语言 | JSON 库 | MP 库 | JSON 判据 | MP struct MapName | MP struct Array | MP enum H |
| --- | --- | --- | --- | --- | --- | --- |
| Rust | serde_json | rmp-serde | SEMANTIC | BYTE-EQUAL | BYTE-EQUAL | BYTE-EQUAL |
| Go | `encoding/json` | `vmihailenco/msgpack/v5` | SEMANTIC | SEMANTIC | SEMANTIC | SEMANTIC |
| C++ | `nlohmann/json` | `msgpack-cxx` | SEMANTIC | SEMANTIC | SEMANTIC | SEMANTIC |
| C# | `System.Text.Json`（+ Newtonsoft 对照） | `MessagePack-CSharp` | SEMANTIC | SEMANTIC | SEMANTIC | SEMANTIC |
| Java | Jackson databind | `msgpack-java` / `msgpack-core` | SEMANTIC | SEMANTIC | SEMANTIC | SEMANTIC |
| TypeScript | Node 原生 `JSON` | `@msgpack/msgpack` | SEMANTIC | SEMANTIC | SEMANTIC | SEMANTIC |
| Python | stdlib `json` | `msgpack` | SEMANTIC | SEMANTIC | SEMANTIC | SEMANTIC |

关键口径：

- **只有 Rust rmp-serde 的 MP 组合承诺 BYTE-EQUAL**；其它语言即使实测字节相同也只
  承诺 SEMANTIC，避免把库版本/默认策略的偶然一致写成契约。
- Go 的 MP 字段一律用 `uint64`；`int64` 会写 `0xd3`，denco `u64` 解码只接受无符号
  tag（MATRIX §4 #6）。C#/Java/TS/Python 的整数策略必须在各自 README 里写清并实测。
- JSON 只承诺语义：字段顺序、空白、转义、浮点文本不保证字节一致。
- enum H 需要各语言手写/显式分派（unit 裸名 / payload 单 entry map）；不假设库
  默认就是 H。

## 5. Rust 侧：配置仍是 case 的 SSOT，语言只做档案

### 5.1 `config.rs`：唯一配置映射（现有结构保留）

```rust
pub(crate) fn config_for_(case: Case) -> DencoConfig {
    match case {
        Case::JsonNull => DencoConfig::Json(JsonFormatConfig::new(MessageConfig {
            order: OrderPolicy::Any,
            unknown: UnknownPolicy::Error,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Null,
        })),
        Case::MpMapName => DencoConfig::Mp(
            MpFormatConfig::map_name_default().with_option_repr(OptionRepr::Null),
        ),
        Case::MpArray => DencoConfig::Mp(MpFormatConfig::array_default()),
        Case::MpEnumH => DencoConfig::Mp(
            MpFormatConfig::map_name_default()
                .with_option_repr(OptionRepr::Null)
                .with_enum_repr(MpEnumRepr::external_name()),
        ),
    }
}
```

**不要**为 Go/C++/C#/Java/TS/Python 各写一份 denco 配置：同一 case 的所有 peer
共享同一份 wire 配置；语言差异只在对端代码。`config.rs` 继续是编码/解码共用的
唯一来源，避免两侧漂移。

### 5.2 `compat.rs`：语言档案（已在本仓库新增）

```rust
pub enum PeerLang { Rust, Go, Cpp, CSharp, Java, TypeScript, Python }
pub enum PeerStatus { InRepo, LegacyGenerated, Planned }

pub struct LangProfile {
    pub lang: PeerLang,
    pub id: &'static str,
    pub source_dir: &'static str,
    pub json_library: &'static str,
    pub mp_library: &'static str,
    pub build: PeerBuild,
    pub status: PeerStatus, // InRepo / LegacyGenerated / Planned
    pub cases: &'static [Case],
    pub byte_equal: &'static [Case],
    pub int_policy: IntPolicy,
    pub notes: &'static str,
}
```

实际文件：`crates/denco_demo/src/compat.rs`。核心函数：

```rust
pub fn byte_equal_required_(case: Case, lang: PeerLang) -> bool {
    // 与 config.rs 的 Rust peer 判据一致：只有 Rust rmp-serde 的 MP 组合。
    lang == PeerLang::Rust && !case.is_json_()
}

pub fn profile_for_(id: &str) -> Option<&'static LangProfile> { /* ... */ }
pub fn supports_case_(lang: PeerLang, case: Case) -> bool { /* ... */ }
```

语言档案只登记“谁、用什么库、支持哪些 case、承诺到哪一级”，不重复 wire 配置。
`run-all.sh` 后续可从这里取默认顺序/判据，避免 bash 与 Rust 两套表。

### 5.3 Rust 服务端：迁移到 `TrEncode` / `TrDecode`

当前 demo 使用 `value.denco_encoder(&config.message)` /
`Record::denco_decoder(&config.message)`。新代码统一用入口 trait：

```rust
use std::alloc::Global;
use abs_denco::message::{DecodeCtx, TrDecode, TrEncode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

fn json_decoder_(config: JsonFormatConfig) -> impl abs_denco::message::TrMessageDecoder<Output = Record> {
    // Record 没有 allocator 参数：Alloc = Global，用 DefaultProvider 占位。
    let ctx = DecodeCtx::<Global, _>::default_alloc(config.message);
    let parser = Record::decoder_with_ctx(ctx);
    JsonDecoder::new(parser, config)
}

fn json_encoder_(value: &Record, config: JsonFormatConfig) -> impl abs_denco::message::TrMessageEncoder<'_> {
    let generator = value.encoder_with_ctx(config.message);
    JsonEncoder::new(generator, config)
}

fn mp_batch_decoder_(config: MpFormatConfig) -> impl abs_denco::message::TrMessageDecoder<Output = Batch> {
    let ctx = DecodeCtx::<Global, _>::default_alloc(config.message);
    let parser = Batch::decoder_with_ctx(ctx);
    MpDecoder::new(parser, config)
}

fn mp_batch_encoder_(value: &Batch, config: MpFormatConfig) -> impl abs_denco::message::TrMessageEncoder<'_> {
    let generator = value.encoder_with_ctx(config.message);
    MpEncoder::new(generator, config)
}
```

要点：

- `Record` / `Batch` 没有 allocator 参数，`TrDecode::Alloc = Global`；`DecodeCtx`
  仍需要一个 provider 来满足统一签名，parser 实际不读它。
- `encoder_with_ctx` 的 ctx 只承载 `MessageConfig`，按值传入；不要传
  `&MessageConfig`（会捕获借用，见 `codec_.rs` 文档）。
- 格式 wrapper（`JsonDecoder` / `MpDecoder` / `JsonEncoder` / `MpEncoder`）不变；
  `TrEncode`/`TrDecode` 只替换“构造 parser/generator”的那一行。
- `protocol.rs` 的四种驱动薄封装、`interop` 的同步内存驱动都按这个模式替换；
  不触碰 `DecodeAction` / `EncodeAction` / wire。

## 6. 各语言 peer 的显式实现要求

每个 `peers/<lang>/` 都必须：

1. 提供独立构建清单（`go.mod` / `CMakeLists.txt` / `*.csproj` / `pom.xml` /
   `package.json` / `requirements.txt`），版本固定；
2. 实现 `docs/PEER_PROTOCOL.md` 的 CLI：
   `--role client --transport uds --path <sock> --case <id> --evidence <dir>`；
3. 写 `<peer>-request.bin` / `<peer>-response.bin`，打印一行 `OK peer=...`；
4. 在自己的 README 给出**不经过 `run-all.sh`** 的直接构建/运行命令；
5. 在 `compat.rs` 的 `LangProfile` 与 `MATRIX.md` 中登记支持的 case/判据。

### 6.1 Go（`peers/go/`）

- 库：标准库 `encoding/json` + `github.com/vmihailenco/msgpack/v5`（版本锁定在
  `go.mod` / `go.sum`）；
- JSON：struct tag `json:"id"` 等，`*string` 表示 `note` (`nil → null`)；
- MP MapName：默认 struct→map；MP Array：`UseArrayEncodedStructs(true)`；
- MP enum H：手写分派（unit 裸名、payload 单 entry map）；
- 整数：字段用 `uint64`，不要用 `int64`；
- 构建：`cd peers/go && go build -o ../../../.tmp/demo-peers/bin/peer_go .`。

### 6.2 C++（`peers/cpp/`）

- 库：`nlohmann/json` + `msgpack-cxx`（系统包或 CMake `find_package`）；
- JSON：`nlohmann::json` object，`note` 显式 null；
- MP MapName：`MSGPACK_DEFINE_MAP`；MP Array：`MSGPACK_DEFINE`；
- MP enum H：`msgpack::packer` 手拼（unit 裸名 / payload 单 entry map）；
- 构建：`cmake -S peers/cpp -B .tmp/demo-peers/cpp-build && cmake --build ...`；
  README 同时给出 `g++ -std=c++20` 的直接命令，方便没有 CMake 的用户；
- 注意 nlohmann 对象 key 可能排序，JSON 只承诺语义。

### 6.3 C#（`peers/csharp/`）

- 库：`System.Text.Json`（BCL）+ `MessagePack-CSharp`；可选 Newtonsoft 仅作 JSON
  对照，不参与协议；
- JSON：`[JsonPropertyName("id")]` 显式小写；`ulong` 对应 denco `u64`；
- MP：`[MessagePackObject]` + `[Key(0)]` 得到 Array，`[Key("id")]` 得到 MapName；
  enum H 用 `MessagePackWriter` 手写；
- 构建：`dotnet build peers/csharp/PeerCsharp.csproj -c Release`；目标框架固定
  （优先 LTS，如 `net8.0`；以当前 CI SDK 为准）；
- `MessagePack-CSharp` 版本固定，记录其整数/契约解析策略。

### 6.4 Java（`peers/java/`）

- 库：Jackson databind（JSON）+ `org.msgpack:msgpack-core`（MP）；
- JSON：Jackson POJO，`@JsonProperty` 固定小写字段；`Long`/`long` 与 denco `u64`
  的映射需实测并写入 README；
- MP：`MessagePacker` 显式写 map/array；enum H 手写；
- 构建：`mvn -q -f peers/java/pom.xml package`；Java 21；
- Jackson 默认 `FAIL_ON_UNKNOWN_PROPERTIES=true`，与 denco `unknown:Error` 一致，
  但两端 schema 必须固定。

### 6.5 TypeScript（`peers/typescript/`）

- 库：Node 原生 `JSON` + `@msgpack/msgpack`；
- JSON：`JSON.stringify` / `JSON.parse`，`note: null`；
- MP：`encode(object)` 得到 MapName；`encode(array)` 得到 Array；enum H 用
  `encode({ [name]: payload })` / 裸字符串手写；
- 整数：只演示 `<= 2^53 - 1` 的安全整数；大 `u64` 用 `BigInt` 不在本 demo 承诺；
- 构建：`npm ci --prefix peers/typescript && npm run build --prefix peers/typescript`；
  使用 `tsconfig.json` 编译到 `dist/`，不依赖 `.tmp/interop-lab/node_modules`。

### 6.6 Python（`peers/python/`）

- 库：标准库 `json` + `msgpack`（`requirements.txt` 固定版本）；
- JSON：`json.dumps(value, ensure_ascii=False)` / `json.loads`；`None → null`；
  空白/转义只影响文本，判据为 SEMANTIC；
- MP：`msgpack.packb(value, use_bin_type=True)`；dict→map，list→array；
  enum H 用 dict/字符串手写；
- 整数：Python 任意精度；但 `msgpack` 实际写出的整数宽度需实测并写入 README；
- 构建/运行：
  `python3 -m venv .tmp/demo-peers/venv && . .tmp/demo-peers/venv/bin/activate
  && pip install -r peers/python/requirements.txt
  && python peers/python/peer.py --role client ...`；
- 不参与任何“隐藏校验器”角色；它和 Go/C++ 一样是协议 peer。

## 7. 构建与编排脚本

### 7.1 `scripts/build-peers.sh`（新，替代 `gen-peers.sh`）

- **只构建入库源码**，不生成任何源码；
- 每个语言一个函数：`build_go_` / `build_cpp_` / `build_csharp_` / `build_java_` /
  `build_ts_` / `build_python_`；
- 工具链缺失 → `SKIP peer=<id>（原因）`；源码编译错误 → `FAIL peer=<id>`；
- 构建产物统一放 `denco/.tmp/demo-peers/bin/`，不污染仓库；
- 输出每个语言的构建日志到 `<run-id>/build/<lang>.log`。

### 7.2 `run-all.sh`

- `--peers` 支持 `rust,go,cpp,csharp,java,ts,python`；
  - 默认 `rust,go,python`（Python 通常可用，作为新默认第二/第三语言）；
  - `--all-peers` 为全部七种；
- `PEERS_DIR` 语义改为“构建输出目录”；源码路径固定 `crates/denco_demo/peers/<lang>`；
- `peer_cmd_for_` 增加 C#/Java/Python；TS 改为 `node peers/typescript/dist/peer.js`；
- `byte_equal_required_` 改由 `compat.rs` 的 id/判据驱动（bash 不再手写）；
- **删除** `--matrix interop-lab`、`prepare-interop.py`、`demo_interop` 与
  `interop.rs` 的 `.tmp/interop-lab` 依赖；
- 证据路径保持 `<case>/<driver>-uds-<lang>/`，build 日志新增 `build/<lang>.log`。

### 7.3 删除/替换清单

| 现有 | 处理 |
| --- | --- |
| `scripts/gen-peers.sh` | 删除；源码进 `peers/<lang>/` |
| `scripts/prepare-interop.py` | 删除；不再有外部 interop-lab 矩阵 |
| `scripts/run-all.sh` 的 `--matrix interop-lab` | 删除 |
| `src/interop.rs` / `demo_interop` bin | 删除（不再有文件矩阵桥） |
| `docs/MATRIX.md` 的 interop-lab 结果 | 用新协议矩阵重跑后替换 |
| `README.md` 的 gen-peers / matrix / CP3 结果 | 重写为当前版本与新矩阵 |

## 8. 迁移阶段（建议按此顺序，多会话）

1. **P0 计划与 Rust 档案**（已完成）：本 dev-note + `compat.rs` + 各语言工程约定；
2. **P1 Rust 侧迁移**（已完成）：`protocol.rs` / `interop.rs` / `checks.rs` 改用
   `TrEncode::encoder_with_ctx` / `TrDecode::decoder_with_ctx`；`config.rs` 与
   `compat.rs` 的字节判据统一；默认构建仍不激活 driver；
3. **P2 Python peer**（已完成）：`peers/python/` + `build-peers.sh` Python 分支 +
   run-all；四驱动 × 4 case 全 PASS；
4. **P3 Go peer 入库**（已完成）：`peers/go/{main.go,go.mod,go.sum,README.md}`；
5. **P4 C++ / TS 入库**（已完成）：`peers/cpp/`（CMake + g++）与
   `peers/typescript/`（package.json + package-lock.json + src/peer.ts）；
6. **P5 C# / Java 入库**（已完成）：`peers/csharp/`（net10.0 + MessagePack 3.1.12）
   与 `peers/java/`（Java 21 + Jackson + msgpack-core），都是真实 UDS 协议 peer；
7. **P6 清理与证据**（已完成）：删除旧脚本/矩阵/bin，`run-all.sh --all-peers`
   PASS=118 FAIL=0 SKIP=1，`MATRIX.md`/`README.md`/`PEER_PROTOCOL.md` 已更新。

每阶段都必须保持：

- `cargo build --workspace` / `cargo test --workspace` 不因 demo 改变默认 test
  target 数；
- 缺工具链的 peer 显式 SKIP，编译错误 FAIL，不为了绿灯删检查；
- 每次只把实际跑过的组合写进 MATRIX。

## 9. 验收标准

- `crates/denco_demo/peers/<lang>/` 每个工程可独立构建（不依赖 `.tmp` 或其它语言）；
- `run-all.sh --all-peers` 对可用工具链跑通 Rust + Go + C++ + C# + Java + TS +
  Python 的全部 case；不可用工具链 SKIP 并在 `report.txt` 列明；
- 没有源码 heredoc、没有 `prepare-interop.py`、没有 `.tmp/interop-lab` 依赖；
- Rust 侧使用 `encoder_with_ctx` / `decoder_with_ctx`，格式 wrapper 与驱动不变；
- `MATRIX.md` 的每个 PASS 都有 `<run-id>/<case>/<driver>-uds-<lang>/` 证据；
- 只有 Rust rmp-serde 的 MP 组合写 BYTE-EQUAL；其它语言写 SEMANTIC；
- 各语言 README 的构建命令可直接复制执行，不依赖 demo 脚本；
- `cargo clippy --workspace --all-targets --all-features -D warnings` / `cargo doc` /
  `format_use_imports.py --check` 保持全绿。

## 10. 风险与待定

1. **工具链可用性**：C#/Java/TS 依赖 `dotnet`/`mvn`/`node`/`npm`，CI 或开发机
   可能缺失；按 peer SKIP，不把缺失当 PASS。是否要求 CI 全装由后续定。
2. **库版本默认差异**：C# `MessagePack-CSharp` 的 Key 形状、Java `msgpack-java`
   的整数宽度、TS `@msgpack/msgpack` 的数字编码、Python `msgpack` 的 `int` 宽度
   都需要逐库实测；`compat.rs` 暂用 `VerifyPerLibrary` 标注，不在文档里猜。
3. **C#/Java 的 JSON 字段命名/未知字段策略**：必须显式注解/配置，否则默认值与
   denco 不一致；各 README 写清。
4. **UDS 仅 Linux**：C#/Java 在 Windows 上需要命名管道或 TCP；本阶段不做。
5. **canonical 模型限制**：u64 安全整数、无 bytes/time/NaN；如需扩展，先改
   `MATRIX.md` 的 UNSUPPORTED 和所有 peer。
6. **`compat.rs` 与 bash 判据重复**：P1 需要让 `run-all.sh` 从 Rust 侧取判据
   （例如 `demo` 增加 `--print-peer-matrix`），否则两套表会漂移。

## 11. 本次已落地的 Rust 侧代码

### P0

- `crates/denco_demo/src/compat.rs`：`PeerLang` / `LangProfile` / `PeerBuild` / `IntPolicy`
  + 七种语言的档案 + `byte_equal_required_` / `profile_for_` / `supports_case_`；
- `crates/denco_demo/src/bin/demo_peer_matrix.rs`：把档案打印成稳定 TSV，供
  `run-all.sh` / CI / 文档生成读取（不依赖 `driver` feature）；
- `crates/denco_demo/src/lib.rs`：逐项 re-export（无 `*`）。

### P1

- `crates/denco_demo/src/protocol.rs`：新增 `record_parser_` / `batch_parser_`，用
  `DecodeCtx::<Global, _>::default_alloc` + `decoder_with_ctx` 构造 parser；
  编码改为 `encoder_with_ctx`；
- `crates/denco_demo/src/interop.rs` / `checks.rs` 同步迁移；
- `crates/denco_demo/src/config.rs` 的 `byte_equal_required_` 委托 `compat.rs` 的 Rust
  profile；
- 旧入口 `denco_encoder` / `denco_decoder` 在 demo 源码中已清零。

### P2

- `crates/denco_demo/peers/python/{peer.py,requirements.txt,README.md}`：stdlib `json` +
  `msgpack`，实现四 case 与统一 CLI/证据/OK 行；
- `crates/denco_demo/peers/README.md`：入库 peer 约定与语言状态；
- `crates/denco_demo/scripts/build-peers.sh`：构建入库 peer；venv 不可用时回退系统
  `python3`（需已装 msgpack），输出 `READY peer=python`；
- `crates/denco_demo/scripts/run-all.sh`：`--peers` 增加 `python`，默认
  `rust,go,python`；`--all-peers` 为 `rust,go,python,cpp,ts`；构建/命令/ready/报告接入；
- `gen-peers.sh` 的 Go 构建增加可写 `GOCACHE`（`.tmp/go-cache`），避免只读 HOME 下
  trim cache 失败；Go 迁移仍属 P3。

### P3–P6（多语言 peer 入库与清理）

- `peers/go/`：`go.mod` / `go.sum` / `main.go` / `README.md`（从 heredoc 提取，
  `uint64` 字段与手写 H 分派保留）；
- `peers/cpp/`：`CMakeLists.txt` / `main.cpp` / `README.md`（CMake 优先，`g++` 回退）；
- `peers/typescript/`：`package.json` / `package-lock.json` / `tsconfig.json` /
  `src/peer.ts` / `README.md`（不再复用 `.tmp/interop-lab/ts/node_modules`）；
- `peers/csharp/`：`PeerCsharp.csproj`（net10.0、MessagePack 3.1.12）/ `Program.cs` /
  `README.md`（`System.Text.Json` + 手写 H；整数用 `ulong`）；
- `peers/java/`：`pom.xml`（Java 21、Jackson 2.23.0、msgpack-core 0.9.12）/
  `src/main/java/lab/peer/PeerJava.java` / `README.md`（`UnixDomainSocketAddress`，
  整数实测 `packLong` 正数写最小无符号 tag）；
- `scripts/build-peers.sh`：六种语言构建编排，`READY`/`SKIP`/`FAIL` 三态，产物统一
  写 `.tmp/demo-peers/`（`bin/peer_*`、`logs/<lang>.log`）；
- `scripts/run-all.sh`：`--peers` 支持七种语言、`--all-peers` 为全量；字节判据从
  `demo_peer_matrix`（`compat.rs`）读取；删除 `--matrix interop-lab`；
- 删除 `scripts/gen-peers.sh`、`scripts/prepare-interop.py`、`src/interop.rs`、
  `src/bin/demo_interop.rs` 与 `Cargo.toml` 的 `demo_interop` 项；
- `src/compat.rs`：七个语言全部 `PeerStatus::InRepo` + 四个 case；
  `PeerStatus` 的 `LegacyGenerated` / `Planned` 仅保留为历史状态 id；
- `.gitignore` 增加 `peers/typescript/{node_modules,dist}` 与 `peers/csharp/{bin,obj}`。

### 验证

- **P6 主证据（全量）**：`run-all.sh --all-peers`（四驱动 × 4 case × 七语言 × UDS +
  sync stdio + 取消自检 + compio self-check）→
  **PASS=118 FAIL=0 SKIP=1**（证据 `20261208-220433-1824321`；SKIP=sync 无取消令牌
  的按设计项）；
- 默认矩阵（Rust+Go+Python，四驱动 × 4 case）：
  **PASS=54 FAIL=0 SKIP=1**（`20261208-214226-4`，历史）；
- Python 单独四驱动 × 4 case：**PASS=20 FAIL=0 SKIP=1**（`20261208-213954-4`，历史）；
- 每语言四 case 字节：Rust MP 三 case BYTE-EQUAL；Go `mp-mapname`/`mp-array`
  117→101 / 69→53（定宽 `0xcf`）；C# JSON 146→137（STJ 转义中文）；其余实测字节
  相同但只承诺 SEMANTIC；
- `cargo test --workspace` / `--all-features`、demo clippy/doc、rustfmt、
  `format_use_imports.py --check` 均通过。

运行：

```bash
cargo run -p denco_demo --bin demo_peer_matrix
# lang  source          json              mp ...  cases  byte_equal ...
```

相关文件：

- [`crates/denco_demo/src/config.rs`](../crates/denco_demo/src/config.rs)
- [`crates/denco_demo/src/model.rs`](../crates/denco_demo/src/model.rs)
- [`crates/denco_demo/src/protocol.rs`](../crates/denco_demo/src/protocol.rs)
- [`crates/denco_demo/docs/PEER_PROTOCOL.md`](../crates/denco_demo/docs/PEER_PROTOCOL.md)
- [`crates/denco_demo/docs/MATRIX.md`](../crates/denco_demo/docs/MATRIX.md)
