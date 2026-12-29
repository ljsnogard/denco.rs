# denco v0.2 跨语言 JSON / MessagePack 互操作 demo

> **状态：P6 完成（2026-12-08）**——七个语言对端全部入库（Rust crate bin +
> Go/C++/C#/Java/TypeScript/Python 在 `peers/`），真实 UDS 协议矩阵全绿：
> `--all-peers` **PASS=116 FAIL=0 SKIP=3**（SKIP 是 sync / tokio / compio 无令牌
> 驱动的取消自检；token 取消由 buffex 演示），
> 证据 `denco/.tmp/demo-results/20261208-220433-1824321/`。旧 `gen-peers.sh`、
> `prepare-interop.py`、`demo_interop`/`interop.rs` 与 `--matrix interop-lab` 已删除。
> 承诺边界见 [`docs/MATRIX.md`](docs/MATRIX.md)。

本 crate（`denco_demo`，`publish = false`）演示**如何用 denco v0.2 的配置与各语言主流
JSON / MessagePack 库按同一份 wire 约定双向互操作**。它不引入新协议：编解码全部由
denco 的 derive 用户入口 + 格式 wrapper 完成，IO 推进全部交给 `abs_denco::driver`
（D0 驱动层），对端只是「真实用户」写法的最小进程。

> 当前能力（P6）：四种驱动全部实测——`driver::sync`（UDS + stdio）、
> `driver::buffex`（sans-io 内存设备，UDS 收整条后驱动）、`driver::tokio`（UDS）、
> `driver::compio`（UDS；不可用或 `--no-compio` 时显式 SKIP）；对端为
> **Rust `serde_json` / `rmp-serde` + Go / C++ / C# / Java / TypeScript / Python**，
> 六种非 Rust 语言都是 `peers/<lang>/` 里可独立构建/运行的工程。另有
> buffex 的取消路径自检（token 取消只保留在 buffex）与 compio 运行时自检。
> **未接入的组合不得在文档/汇报中宣称已支持。**

---

## 1. 目录结构

```text
crates/denco_demo/
├── Cargo.toml                 # publish=false；driver 是**非默认** feature（见 §3）
├── README.md                  # 本文件
├── peers/                     # **入库的多语言 peer 工程**（七个语言）
│   ├── README.md              # 构建/协议约定与状态表
│   ├── go/                    # go.mod / go.sum / main.go / README.md
│   ├── cpp/                   # CMakeLists.txt / main.cpp / README.md
│   ├── csharp/                # PeerCsharp.csproj / Program.cs / README.md
│   ├── java/                  # pom.xml / src/main/java/lab/peer/PeerJava.java / README.md
│   ├── typescript/            # package.json / package-lock.json / tsconfig.json / src/peer.ts
│   └── python/                # requirements.txt / peer.py / README.md
├── docs/
│   ├── PEER_PROTOCOL.md       # UDS/stdio 协议、时序、EOF 边界、退出码
│   └── MATRIX.md              # case × 对端 × 驱动的判据矩阵 + 不兼容项
├── fixtures/canonical.json    # canonical 语义值
├── src/
│   ├── lib.rs                 # 逐项导出（无 `*`）
│   ├── compat.rs              # Rust 侧语言档案 / 判据（compat/*）
│   ├── model.rs               # Record/Meta（canonical）+ Batch/Kind（enum 四形态）
│   ├── config.rs              # case 表 → denco 配置的唯一映射 + 字节级判据
│   ├── cli.rs                 # demo/peer 统一命令行
│   ├── transport.rs           # UDS / stdio 设备与生命周期
│   ├── protocol.rs            # demo 服务端：四驱动 × 解码 → 校验 → 编码回写
│   ├── checks.rs              # 取消路径自检（buffex）+ compio 运行时自检
│   ├── peers.rs               # Rust serde_json / rmp-serde 对端
│   └── bin/
│       ├── demo_*.rs          # 四驱动服务端
│       ├── demo_peer_matrix.rs # 打印 Rust 侧语言/判据 TSV
│       ├── peer_serde_json.rs # Rust JSON 对端
│       └── peer_rmp_serde.rs  # Rust MessagePack 对端
└── scripts/
    ├── run-all.sh             # 一键编排：构建、逐 case 起进程、判定、证据落盘
    └── build-peers.sh         # 构建入库 peers/（六种语言）
```

设计口径：**新对端必须入库到 `peers/<lang>/`**，用该语言自己的工具链构建；`run-all.sh`
的字节判据从 `demo_peer_matrix`（`compat.rs`）读取，bash 只保留驱动/传输维度。

---

## 2. 前置条件

| 依赖 | 版本/说明 | 用途 |
| --- | --- | --- |
| Rust nightly | 1.102 左右；`driver` feature 的依赖（gen_mcf2/abs_buff）需要 nightly | demo 与 Rust 对端 |
| Go | 1.24+；`github.com/vmihailenco/msgpack/v5 v5.4.1`（`peers/go/go.mod` / `go.sum` 锁定） | go 对端 |
| C++ | g++ 14+ / CMake 3.20+；`nlohmann/json`、`msgpack-cxx`（Debian：`libmsgpack-cxx-dev`） | cpp 对端 |
| C# | .NET SDK 10+；`MessagePack` 3.1.12（NuGet） | csharp 对端 |
| Java | JDK 21+、Maven 3.9+；Jackson databind + `msgpack-core` 0.9.12 | java 对端 |
| Node | Node 20+、npm；`@msgpack/msgpack` 3.1.3、TypeScript 7.0.2 | ts 对端 |
| Python | Python 3.10+；`msgpack==1.0.3`（见 `peers/python/requirements.txt`） | python 对端 |
| Linux UDS | `std::os::unix::net` / `tokio` / `compio` 都走 Unix domain socket | 传输 |
| 常用工具 | `mktemp` / `timeout` / `cmp` / `xxd` / `mkfifo` | `run-all.sh` |

> 工具链缺失时，`run-all.sh` 对该 peer **显式 SKIP**（`--strict` 时 SKIP→FAIL）；
> 默认矩阵是 Rust + Go + Python（Go/Python 通常可用），`--all-peers` 才要求六种
> 非 Rust 工具链齐全。

---

## 3. 两种构建方式（重要）

驱动能力是 demo 的**非默认 feature** `driver`，所以有两种构建方式，不要混用：

### 3.1 默认构建（workspace/CI 基线）

```bash
cargo build -p denco_demo --offline            # 构建 demo lib + 两个 Rust peer bin
cargo build --workspace --offline              # workspace 全量构建（同样不构建 driver bin）
cargo test --workspace --offline               # 默认测试基线不变
```

- 默认 feature 为空：**不引入** `abs_denco` 的 driver feature、tokio/compio 与格式 crate；
- 因此只构建 lib（`cli`/`config`/`transport`/`peers`）与 `peer_serde_json`、
  `peer_rmp_serde` 两个对端 bin；`demo_sync`（及 CP2 的其它驱动 bin）由
  `required-features = ["driver"]` 门控，**默认不构建**；
- 该模式保证加入 demo 后 workspace 默认可执行 test target 数不增（36 runs / 354 passed
  与基线一致，见 CP1 证据）。

### 3.2 demo 可执行构建（真正跑互操作）

```bash
cargo build -p denco_demo --bins --features driver --offline
# 或直接：
crates/denco_demo/scripts/run-all.sh
```

`run-all.sh` 内部即用此模式（`--no-build` 时复用 `$CARGO_TARGET_DIR/debug` 已有 bin）。

**为什么 `driver` 非默认？** workspace 级 feature 统一会把默认依赖里的
`abs_denco/driver` 泄漏给同 workspace 的 `abs_denco`，从而激活它 4 个带
`required-features = ["driver-*"]` 的 D0 集成测试 target（`driver_{stdio,buffex,tokio,
compio}_`，45 个测试）：默认可执行 test target 会从 36 变 40、passed 从 354 变 399。
把驱动放到非默认 feature 后该基线保持不变（用户已拍板采用此方案）。

---

## 4. 快速开始

```bash
cd /root/projects/me.noli/old-cantare/denco

# 默认：四种驱动 × Rust+Go+Python × 全部 case（UDS）+ sync stdio 对照 + 取消自检
crates/denco_demo/scripts/run-all.sh

# 全部七个语言（Rust + 六个入库 peer；工具链缺失的按 peer SKIP）
crates/denco_demo/scripts/run-all.sh --all-peers

# CI 严格模式：任何 SKIP（缺工具链）都算 FAIL（sync 无令牌的取消项除外）
crates/denco_demo/scripts/run-all.sh --all-peers --strict

# 只跑某个/某几个驱动、对端或 case
crates/denco_demo/scripts/run-all.sh --drivers sync,buffex
crates/denco_demo/scripts/run-all.sh --drivers tokio,compio --peers rust,go,python
crates/denco_demo/scripts/run-all.sh --peers rust
crates/denco_demo/scripts/run-all.sh --peers rust,cpp,csharp --cases mp-array,mp-enum-h

# 复用已构建产物（不跑 cargo/peer 构建；适合只改文档/脚本时复跑证据）
crates/denco_demo/scripts/run-all.sh --no-build

# 显式跳过 compio（会打印 SKIP 并注明验收第 3 条不通过，不静默降级）
crates/denco_demo/scripts/run-all.sh --no-compio

# 单独构建某几个入库 peer（产物在 .tmp/demo-peers/）
crates/denco_demo/scripts/build-peers.sh go cpp java
```

- 退出码：任一 FAIL → 1；SKIP 不致命（汇总中列出）；参数错误 → 2。
- 每个 case 使用 `mktemp -d /tmp/denco-demo-XXXXXX` 短路径，进程 `timeout 30`；
  UDS 路径远低于 ~108 B 上限。
- 证据落盘：`denco/.tmp/demo-results/<run-id>/`（每 case 的 request/response 原始
  字节、demo/peer 日志、`byte-equal.txt`、各语言 `build/<lang>.log`）与 `report.txt`。
- 构建产物：cargo 用 `denco/.tmp/target-demo`，多语言 peer 用
  `denco/.tmp/demo-peers/`（均被 `.gitignore` 忽略）。

单独运行某一个进程（调试用）：

```bash
DEMO=/root/projects/me.noli/old-cantare/denco/.tmp/target-demo/debug
T=$(mktemp -d /tmp/denco-demo-XXXXXX)
# 服务端 bin 按驱动选：demo_sync / demo_buffex / demo_tokio / demo_compio
"$DEMO/demo_tokio" --role server --transport uds --path "$T/uds.sock" --case mp-array
# 对端：Rust crate bin
"$DEMO/peer_rmp_serde" --role client --transport uds --path "$T/uds.sock" --case mp-array --evidence "$T"
# 或入库的其它语言（先 scripts/build-peers.sh <lang>）
denco/.tmp/demo-peers/bin/peer_go --role client --transport uds --path "$T/uds.sock" --case mp-array --evidence "$T"
node crates/denco_demo/peers/typescript/dist/peer.js --role client --transport uds --path "$T/uds.sock" --case mp-array --evidence "$T"
rm -rf "$T"

# 驱动自检（无需对端）：取消路径与 compio 运行时
"$DEMO/demo_tokio"  --cancel-demo --case json-null
"$DEMO/demo_compio" --self-check  --case json-null
```

---

## 5. 配置映射（denco ↔ 对端）

case 的 denco 配置只在 `src/config.rs` 构造；对端侧表示见各 `peers/<lang>/README.md`。
判据定义见 [`docs/MATRIX.md`](docs/MATRIX.md)。

| case | 格式/布局 | denco 配置 | Rust 对端 | 非 Rust 对端（六语言） | 判据 |
| --- | --- | --- | --- | --- | --- |
| `json-null` | JSON object | `JsonFormatConfig::new(MessageConfig{order:Any, unknown:Error, duplicate:Error, option_repr:Null})` | `serde_json`（`None→null`） | 各库 object + 显式 `null`（C# STJ 默认转义中文） | SEMANTIC（JSON 不承诺字节一致） |
| `mp-mapname` | MP struct MapName | `MpFormatConfig::map_name_default().with_option_repr(Null)` | `rmp_serde::to_vec_named` | Go 默认 struct→map（`uint64` 定宽）；C++ `MSGPACK_DEFINE_MAP`；C# `[Key("id")]`；Java/TS/Python 手写 map | Rust: **BYTE-EQUAL**；其它 SEMANTIC |
| `mp-array` | MP struct Array | `MpFormatConfig::array_default()`（默认 Null） | `rmp_serde::to_vec` | Go `UseArrayEncodedStructs(true)`；C++ `MSGPACK_DEFINE`；C# `[Key(0)]`；Java/TS/Python 手写位置数组 | Rust: **BYTE-EQUAL**；其它 SEMANTIC |
| `mp-enum-h` | MP MapName + enum H | `map_name_default().with_option_repr(Null).with_enum_repr(MpEnumRepr::external_name())` | `rmp_serde::to_vec_named` + serde 默认外部标签 = H | 六语言都手写 H 分派（unit 裸名 / payload 单 entry map） | Rust: **BYTE-EQUAL**；其它 SEMANTIC |

> JSON 只承诺语义互解：字段顺序、转义、浮点文本都不保证字节一致（C# STJ 的
> `\uXXXX` 转义就是典型例子：请求 146 B、响应 137 B，语义一致）。
>
> 各语言的整数策略与实测结论写在各 `peers/<lang>/README.md`；共同约束是 denco 的
> MP `u64` 只接受无符号 tag。

---

## 6. 驱动选择

四种驱动都通过 D0 的 `abs_denco::driver` 现成 API 调用，协议与判据完全一致：

| 驱动 | bin | 设备 | 传输 | 取消路径 | 说明 |
| --- | --- | --- | --- | --- | --- |
| `driver::sync` | `demo_sync` | `std::io::Read/Write` | UDS + stdio | **无令牌**（D0 设计：靠设备读超时/信号） | 阻塞驱动；stdio 对照路径仅此驱动 |
| `driver::buffex` | `demo_buffex` | `SliceBuffRead`/`SliceBuffWrite`（内存） | UDS（先收整条再 sans-io 驱动） | 预先取消令牌 → `Cancelled` | 无 async runtime；`block_on` 驱动 |
| `driver::tokio` | `demo_tokio` | tokio UDS 读/写半部（按值） | UDS | 无令牌（drop future 取消） | must not `tokio::spawn`（future 非 Send）；stable 可用 |
| `driver::compio` | `demo_compio` | compio UDS（按值） | UDS | 无令牌（drop future 取消） | 必须在 compio runtime 内；`--self-check` 探测 io_uring；`--no-compio` 或自检失败时显式 SKIP；stable 可用 |

- `run-all.sh` 的 compio 项在 `--no-compio` 或 `--self-check` 失败时打印
  `SKIP driver=compio ...（验收第 3 条 compio 项不通过）`，**不静默降级**；
- 取消自检：`demo_buffex --cancel-demo --case json-null`（token 取消只在 buffex）；
  sync 无令牌、tokio / compio 是普通 `async fn`（取消靠 drop future），这三项按设计
  显式 SKIP（不是失败）；
- 约定：demo 内**不得**手写 `feed` 循环、不得复制 `tests/support` 的驱动代码、不得
  使用 `unsafe`；每个驱动 bin 的 `main` 只做「socket 生命周期 + CLI + 一行驱动调用」。
- 驱动 API 与 feature 的最终清单见 §12（与
  [`dev-notes/2026-12-06-abs-denco-driver-layer.md`](../dev-notes/2026-12-06-abs-denco-driver-layer.md)
  一致）；D0 返工后 `InitError`/`DriverError::Init` 已移除，demo 未引用这两项。

---

## 7. 如何新增对端

### 7.1 Rust 对端（入 demo crate 源码）

1. 在 `src/peers.rs` 增加**平行的 serde 类型**（不要给 demo 用户类型强加 serde 依赖）
   与 `run_<peer>(cli)` 入口：构造请求字节 → `exchange_` → 逐字段校验 → 落证据；
2. `Cargo.toml` 登记新 bin（保持 `test = false`；如依赖驱动则加
   `required-features = ["driver"]`）；
3. `scripts/run-all.sh` 的 `peer_for_case_` / `peer_bin_` 映射中登记（或新增专用
   case 分支）；
4. 更新 `docs/MATRIX.md` 的 case × 对端 × 判据行。

### 7.2 非 Rust 对端（入库工程，P6 起全部就位）

六个语言都已入库：`peers/{go,cpp,csharp,java,typescript,python}/`，每个目录有自己的
依赖清单、README 与**可直接复制执行**的构建/运行命令；`scripts/build-peers.sh` 只做
编排（工具链缺失 → `SKIP`，编译错误 → `FAIL`）。

| 语言 | 库 | 构建 | 运行 |
| --- | --- | --- | --- |
| Go | `encoding/json` + `vmihailenco/msgpack v5` | `cd peers/go && go build -o peer_go .` | `./peer_go …` |
| C++ | `nlohmann/json` + `msgpack-cxx` | CMake 或 `g++ -std=c++20 -O2 -o peer_cpp main.cpp` | `./peer_cpp …` |
| C# | `System.Text.Json` + `MessagePack-CSharp` | `dotnet build -c Release --artifacts-path …` | `dotnet PeerCsharp.dll …` |
| Java | Jackson + `msgpack-core` | `mvn -f peers/java/pom.xml package` | `java -cp classes:deps/* lab.peer.PeerJava …` |
| TypeScript | 原生 `JSON` + `@msgpack/msgpack` | `npm ci && npm run build` | `node dist/peer.js …` |
| Python | stdlib `json` + `msgpack` | venv / 系统 `python3` | `python3 peer.py …` |

新增/迁移语言时：

1. 在 `peers/<lang>/` 写源码 + 依赖清单 + README，**不得**用 heredoc 生成；
2. 在 `scripts/build-peers.sh` 增加构建函数，输出 `READY peer=<lang>` 或
   `SKIP peer=<lang>（原因）`；源码编译错误必须是 `FAIL`；
3. 对端实现 §8 的 CLI 与协议（先写自己的编码 → 关闭写半部 → 读到 EOF → 校验 demo
   响应）；证据文件命名 `<peer>-request.bin` / `<peer>-response.bin`；
4. 在 `src/compat.rs` 的 `LangProfile`、`run-all.sh` 的 `--peers`/`peer_cmd_for_`
   与 `docs/MATRIX.md` 登记。

---

## 8. 协议摘要

完整约定见 [`docs/PEER_PROTOCOL.md`](docs/PEER_PROTOCOL.md)：

- **每连接一条消息、双向各一条**；JSON / MessagePack 都是自定界格式，因此**没有
  长度前缀**；四种驱动共用同一协议，唯一差别是服务端 bin 与使用的驱动 API；
- 对端（client）先写自己的编码，demo（server）解码到 `Success` → 语义校验 → 回写
  denco 编码 → 关闭写半部；对端读到 EOF 即响应结束；
- `buffex` 驱动的字节传输仍是 UDS：先读到对端写半部关闭（`read_to_end`），再把
  整条消息交给无 runtime 的 sans-io 驱动，响应字节写回同一 socket；
- `sync` 额外支持 stdio 双 FIFO 对照路径（其它驱动仅 UDS）；
- 统一 CLI：`<bin> --role server|client --transport uds|stdio --case <id>
  [--path <sock>] [--evidence <dir>]`；Rust 对端是 crate bin，其余六种是
  `peers/<lang>/` 的独立工程（go/cpp/csharp/java 直接执行、ts 用
  `node dist/peer.js`、python 用解释器），CLI 完全一致；
- 证据：每个 case 的 request/response 原始字节 + 双方日志 +（按判据）`byte-equal.txt`。

---

## 9. 证据与判定

证据根目录：`denco/.tmp/demo-results/<run-id>/`

```text
<run-id>/
├── report.txt                     # run-id、drivers/peers/cases、peers_ready、rust_byte_equal_cases、逐条 PASS/FAIL/SKIP
├── build.log / build-peers.log    # cargo 构建 / 六个入库 peer 的构建编排日志
├── build/<lang>.log               # 各语言构建日志（go/cpp/csharp/java/ts/python）
├── self-check/compio.log          # compio 运行时自检（io_uring/UDS）
├── cancel/<driver>/<driver>.log   # 取消路径自检日志（buffex；其余驱动按设计 SKIP）
├── <case>/<driver>-uds-<peer>/    # 四驱动 × 七语言对端
│   ├── demo.log / peer.log        # 双方日志（各含一行 OK）
│   ├── <peer>-request.bin         # 对端 → denco 的原始字节
│   ├── <peer>-response.bin        # denco → 对端的原始字节
│   └── byte-equal.txt             # 仅 BYTE-EQUAL case：字节数 + hex + cmp 结果
└── <case>/sync-stdio-<peer>/ ...  # stdio 对照路径（仅 sync + Rust 对端）
```

`--all-peers` 时 peer 目录为
`serde_json`/`rmp_serde`/`go`/`cpp`/`csharp`/`java`/`ts`/`python`。

判定分级（详见 MATRIX）：

- **BYTE-EQUAL**：`cmp <peer>-request.bin <peer>-response.bin` 必须一致；
- **SEMANTIC**：双方各自解码后逐字段与 canonical 语义比较（demo 侧对解码值做
  `==` 校验，对端侧用对端库解码再校验）；
- **SKIP**：环境/实现缺失，必须显式打印并在 `report.txt` 汇总，不得静默降级；
- **UNSUPPORTED**：默认配置下不兼容（见 MATRIX §不兼容项），不得声称支持。

---

## 10. 不兼容项（摘要，完整版见 MATRIX）

- JSON bytes：denco 数字数组 vs Go/C#/Java/TS 的 base64（TS `Uint8Array` 还会变对象）；
- 128 位整数：仅 rmp-serde 的 `u128/i128` 与 denco 同形（MP `bin16` BE）；
- Date/time/ext：denco 无时间类型/ext 抽象，对端默认 timestamp ext 无对应；
- NaN/±Inf：denco JSON 编码报错，而 serde_json/nlohmann/JSON.stringify 写 `null`；
- `MapTag` 布局：denco 私有的 FNV tag 整数 key，没有库默认对应；
- Go 定宽整数：vmihailenco 对 `int64` 字段默认写 `int64` tag（0xd3），而 **denco 的
  `u64` 解码只接受无符号 tag**，会报 `InvalidTag`；对端需用 `uint64` 字段（demo
  采用）或 `UseCompactInts`。字节与 denco 最小编码不同，但语义可互解；
- `u64 > 2^53` 经 JS：TS `number` 丢精度，只演示安全整数；
- JSON enum：denco 固定 `["V", payload]`，与 serde 外部标签 / 其它语言约定不同，
  **本 demo 不在 JSON 做 enum**；
- `rmp-serde` 的 `Vec<u8>` 默认数字数组（denco 是 MP `bin`），需 `serde_bytes`；
- Jackson 默认未知字段报错（比 denco 更严），schema 必须固定；
- MP `Bare`/`Skip` 组合：`Bare` payload 不是单个自定界值，`UnknownPolicy::Skip`
  无法安全跳过，本 demo 不使用该组合。

---

## 11. 最终状态与验收自查（诚实报告）

P6 最终证据（完整构建）：

| run-id | 命令 | 结果 |
| --- | --- | --- |
| `20261209-000527-1853346` | `run-all.sh --all-peers`（tokio / compio 去令牌后的当前主证据） | **PASS=116 FAIL=0 SKIP=3** |
| `20261208-220433-1824321` | 同上（tokio / compio 仍带令牌的 P6 证据） | PASS=118 FAIL=0 SKIP=1（历史） |
| `20261208-214226-4` | `run-all.sh`（P1/P2 默认：Rust+Go+Python） | PASS=54 FAIL=0 SKIP=1（历史） |
| `20261206-023910-674337` | 旧 CP3 主证据（含已删除的 interop-lab 矩阵） | PASS=71 FAIL=0 SKIP=1（历史） |

3 个 SKIP 都是「无令牌驱动」的按设计项：sync（靠设备超时/信号）、tokio / compio
（普通 `async fn`，取消靠 drop future）；token 取消只由 buffex 演示，`--strict` 下
也不转 FAIL。

`dev-notes/2026-12-08-demo-multilang-rebuild.md` §9 验收标准逐条：

1. **`peers/<lang>/` 每个工程可独立构建**：Go/C++/C#/Java/TS/Python 都只用各自
   工具链（README 的直接命令已实测），不依赖 `.tmp` 或其它语言；
2. **`run-all.sh --all-peers` 七语言 × 四驱动 × 4 case 全 PASS**（116），工具链缺失
   时 SKIP 并写进 `report.txt`；
3. **无源码 heredoc、无 `prepare-interop.py`、无 `.tmp/interop-lab` 依赖**；
4. **Rust 侧使用 `encoder_with_ctx` / `decoder_with_ctx`**，格式 wrapper 与驱动不变；
5. **`MATRIX.md` 的每个 PASS 都有证据**：112 条 UDS + 2 条 stdio 全部落在
   `<run-id>/<case>/<driver>-uds-<lang>/`；
6. **只有 Rust rmp-serde 的 MP 组合写 BYTE-EQUAL**（13 份 `byte-equal.txt`），
   其它语言写 SEMANTIC；
7. **各语言 README 的构建命令可直接复制执行**；
8. **`cargo test --workspace` / `--all-features`、demo clippy/doc、
   `format_use_imports.py --check` 全绿**（P6 收尾验证）。

**剩余风险 / 已知边界**：六种非 Rust peer 依赖本机工具链（go/g++/dotnet/mvn/node/
python），缺失时 SKIP（`--strict` 则 FAIL）；C# JSON 因 STJ 默认转义中文请求为 146 B
（语义一致）；Go MP 定宽 `uint64` 117/69 B（语义一致）；Java `packLong` 用有符号
`long` 存储，超出 `2^63-1` 的 u64 不在本 demo 范围；所有非 Rust 语言只承诺 SEMANTIC。

---

## 12. D0 最终 API 与 feature（交叉引用）

与 [`dev-notes/2026-12-06-abs-denco-driver-layer.md`](../dev-notes/2026-12-06-abs-denco-driver-layer.md)
一致（D0 返工最终提交）：

| 项 | 最终 API |
| --- | --- |
| 错误 | `driver::DriverError` 五变体：`Machine` / `Io` / `Cancelled` / `UnexpectedEof{sum}` / `Contract`；**无 `InitError` / `Init`** |
| 同步 | `driver::sync::{DEFAULT_WINDOW, decode, decode_with_window, encode, encode_with_window}`（无令牌） |
| buffex | `driver::buffex::{block_on, decode, encode}` + `abs_buff` 设备 trait re-export（no_std，无 runtime；写侧 unsafe 直写、API 不变） |
| tokio | `driver::tokio::{DEFAULT_WINDOW, decode, decode_with_window, encode, encode_with_window, encode_close, encode_close_with_window, CancelledToken, NonCancellableToken}`（直接收 tokio `AsyncRead/AsyncWrite`，按值） |
| compio | 与 tokio 同构（直接收 compio 设备，runtime 内轮询，不 spawn） |
| feature | `driver-std` / `driver-buffex` / `driver-tokio` / `driver-compio` 细粒度；`driver-tokio`/`driver-compio` **不再隐含** `driver-buffex`；umbrella `driver` 一次全开（demo 使用的就是它） |

demo 的 `driver` 是非默认 feature：默认 `cargo build/test` 不引入驱动依赖、不改变
workspace 默认可执行 test target 数；演示可执行文件用
`cargo build -p denco_demo --bins --features driver --offline` 构建（`run-all.sh` 内部
就是这么做的）。
