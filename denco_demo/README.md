# denco v0.2 跨语言 JSON / MessagePack 互操作 demo

> **2026-12-08 重写计划**：本文件记录的是旧 CP3 基线；新的多语言（含 Python）
> 显式 peer 工程与迁移阶段见
> [`../dev-notes/2026-12-08-demo-multilang-rebuild.md`](../dev-notes/2026-12-08-demo-multilang-rebuild.md)。
> 在计划完成前，旧结果仅作历史参考；未实际重跑的组合不得当作当前承诺。

> **P1/P2 当前状态（2026-12-08）**：Rust 协议已迁移到
> `TrEncode::encoder_with_ctx` / `TrDecode::decoder_with_ctx`；Python peer 已入库到
> [`peers/python/`](peers/python/)（stdlib `json` + `msgpack`），由
> [`scripts/build-peers.sh`](scripts/build-peers.sh) 构建。默认矩阵为
> Rust + Go + Python，四种驱动 × 4 case = **PASS=54 FAIL=0 SKIP=1**（唯一 SKIP 是
> sync 无取消令牌的按设计 SKIP）。C#/Java 与 Go/C++/TS 的入库迁移仍按
> P3–P5 进行。

本 crate（`denco_demo`，`publish = false`）演示**如何用 denco v0.2 的配置与各语言主流
JSON / MessagePack 库按同一份 wire 约定双向互操作**。它不引入新协议：编解码全部由
denco 的 derive 用户入口 + 格式 wrapper 完成，IO 推进全部交给 `abs_denco::driver`
（D0 驱动层），对端只是「真实用户」写法的最小进程。

> 当前状态（**CP3 最终**）：四种驱动全部实测——`driver::sync`（UDS + stdio）、
> `driver::buffex`（sans-io 内存设备，UDS 收整条后驱动）、`driver::tokio`（UDS）、
> `driver::compio`（UDS；不可用或 `--no-compio` 时显式 SKIP）；对端为
> **Rust `serde_json` / `rmp-serde` + Go / C++ / TS**（后三者由 `gen-peers.sh`
> 生成到 `denco/.tmp/demo-peers/`，不入库）；另有 buffex/tokio/compio 取消路径自检、
> compio 运行时自检，以及可选的 **interop-lab 五语言文件矩阵**
> （`--matrix interop-lab`：denco→5 语言 + 5 语言→denco）。
> 默认矩阵（Rust+Go+四驱动）全绿；可选矩阵 6/6 中立校验通过、反向 9/10 + 1 条
> 有据可查的 SKIP（Go msgpack int64 tag，见 MATRIX §4 #6）。
> **未接入的组合不得在文档/汇报中宣称已支持。**

---

## 1. 目录结构

```text
denco_demo/
├── Cargo.toml                 # publish=false；driver 是**非默认** feature（见 §3）
├── README.md                  # 本文件
├── peers/                     # **入库的多语言 peer 工程**
│   ├── README.md              # 各语言构建/协议约定
│   └── python/                # P2 已完成：peer.py + requirements.txt + README.md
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
│   ├── checks.rs              # 取消路径自检（buffex/tokio/compio）+ compio 运行时自检
│   ├── interop.rs             # 旧 interop-lab 文件矩阵桥（P6 删除）
│   ├── peers.rs               # Rust serde_json / rmp-serde 对端
│   └── bin/
│       ├── demo_*.rs          # 四驱动服务端
│       ├── demo_peer_matrix.rs # 打印 Rust 侧语言/判据 TSV
│       ├── demo_interop.rs    # 旧文件矩阵桥（P6 删除）
│       ├── peer_serde_json.rs # Rust JSON 对端
│       └── peer_rmp_serde.rs  # Rust MessagePack 对端
└── scripts/
    ├── run-all.sh             # 一键编排：构建、逐 case 起进程、判定、证据落盘
    ├── build-peers.sh         # **构建入库 peers/**（P2：Python）
    ├── gen-peers.sh           # 过渡：仍生成 Go/C++/TS（P3–P5 迁入后删除）
    └── prepare-interop.py     # 过渡：旧 interop-lab 矩阵（P6 删除）
```

设计口径（P1/P2 起）：**新对端必须入库到 `peers/<lang>/`**，用该语言自己的工具链
构建；Python 已完成。Go/C++/TS 仍是旧 `gen-peers.sh` 过渡路径，C#/Java 仍只在
旧 `.tmp/interop-lab`；它们会在 P3–P5 迁入 `peers/` 后删除生成器与外部矩阵。

---

## 2. 前置条件

| 依赖 | 版本/说明 | 用途 |
| --- | --- | --- |
| Rust nightly | 1.102 左右；`driver` feature 的依赖（gen_mcf2/abs_buff）需要 nightly | demo 与对端 |
| Go | 1.24+；`github.com/vmihailenco/msgpack/v5 v5.4.1` 需已在模块缓存 | P3 前仍由 `gen-peers.sh` 生成并构建 |
| Python | Python 3.10+；`msgpack==1.0.3`（见 `peers/python/requirements.txt`） | P2 已完成；`build-peers.sh` 构建 |
| Linux UDS | `std::os::unix::net` / `tokio` / `compio` 都走 Unix domain socket | 传输 |
| 常用工具 | `mktemp` / `timeout` / `cmp` / `xxd` / `mkfifo` | `run-all.sh` |
| 可选：C++ | g++ 14+、nlohmann/json、msgpack-cxx（Debian：`libmsgpack-cxx-dev`） | `--all-peers` 的 cpp 对端 |
| 可选：TS | Node 24+ 与 `@msgpack/msgpack`（复用 `.tmp/interop-lab/ts/node_modules`） | `--all-peers` 的 ts 对端 |
| 可选：矩阵 | python3-msgpack（`.tmp/interop-lab/verify.py` 已用） | 旧 `--matrix interop-lab`（P6 删除） |

> 可选工具链缺失时，`run-all.sh` 对该 peer/matrix **显式 SKIP**（`--strict` 时
> SKIP→FAIL）；默认矩阵要求 Rust nightly + Go + Python（Python 通常使用系统
> `python3` + msgpack），因此默认运行始终可绿。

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
denco_demo/scripts/run-all.sh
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

# 默认跑四种驱动 × Rust+Go+Python 对端 × 全部 case（UDS）+ sync 的 stdio 对照 + 取消自检
denco_demo/scripts/run-all.sh

# 全部**已接入** 对端（Rust + Go + Python + C++ + TS；工具链缺失的按 peer SKIP）
denco_demo/scripts/run-all.sh --all-peers

# 追加 interop-lab 五语言文件矩阵（denco→5语言 + 5语言→denco）
denco_demo/scripts/run-all.sh --all-peers --matrix interop-lab

# CI 严格模式：任何 SKIP（缺工具链/缺矩阵）都算 FAIL（sync 无令牌的取消项除外）
denco_demo/scripts/run-all.sh --all-peers --matrix interop-lab --strict

# 只跑某个/某几个驱动、对端或 case
denco_demo/scripts/run-all.sh --drivers sync,buffex
denco_demo/scripts/run-all.sh --drivers tokio,compio --peers rust,go,python
denco_demo/scripts/run-all.sh --peers rust
denco_demo/scripts/run-all.sh --peers rust,go,python,cpp,ts --cases mp-array,mp-enum-h

# 复用已构建二进制（不跑 cargo build；适合 D0/核心 crate 正在改动时复跑证据）
denco_demo/scripts/run-all.sh --no-build

# 显式跳过 compio（会打印 SKIP 并注明验收第 3 条不通过，不静默降级）
denco_demo/scripts/run-all.sh --no-compio

# 可选矩阵（interop-lab 文件矩阵；目录缺失时 SKIP）
denco_demo/scripts/run-all.sh --matrix interop-lab
```

- 退出码：任一 FAIL → 1；SKIP 不致命（汇总中列出）；参数错误 → 2。
- 每个 case 使用 `mktemp -d /tmp/denco-demo-XXXXXX` 短路径 + `trap` 清理，每个进程
  `timeout 30`；UDS 路径远低于 ~108 B 上限。
- 证据落盘：`denco/.tmp/demo-results/<run-id>/`（每 case 的 request/response 原始
  字节、demo/peer 日志、`byte-equal.txt`）与 `report.txt`。

单独运行某一个进程（调试用）：

```bash
T=$(mktemp -d /tmp/denco-demo-XXXXXX)
# 服务端 bin 按驱动选：demo_sync / demo_buffex / demo_tokio / demo_compio
$CARGO_TARGET_DIR/debug/demo_tokio --role server --transport uds --path "$T/uds.sock" --case mp-array
$CARGO_TARGET_DIR/debug/peer_rmp_serde --role client --transport uds --path "$T/uds.sock" --case mp-array --evidence "$T"
rm -rf "$T"

# 驱动自检（无需对端）：取消路径与 compio 运行时
$CARGO_TARGET_DIR/debug/demo_tokio  --cancel-demo --case json-null
$CARGO_TARGET_DIR/debug/demo_compio --self-check  --case json-null
```

---

## 5. 配置映射（denco ↔ 对端）

case 的 denco 配置只在 `src/config.rs` 构造；对端侧表示见各 peer 实现。判据定义见
[`docs/MATRIX.md`](docs/MATRIX.md)。

| case | 格式/布局 | denco 配置 | Rust 对端 | Go 对端 | 判据 |
| --- | --- | --- | --- | --- | --- |
| `json-null` | JSON object | `JsonFormatConfig::new(MessageConfig{order:Any, unknown:Error, duplicate:Error, option_repr:Null})` | `serde_json`（`None→null`） | `encoding/json`（`*string` nil→null） | SEMANTIC（JSON 不承诺字节一致） |
| `mp-mapname` | MP struct MapName | `MpFormatConfig::map_name_default().with_option_repr(Null)` | `rmp_serde::to_vec_named` | `vmihailenco` 默认 struct→map（uint64 字段） | Rust: **BYTE-EQUAL**；Go: SEMANTIC（定宽整数） |
| `mp-array` | MP struct Array | `MpFormatConfig::array_default()`（默认 Null） | `rmp_serde::to_vec` | `vmihailenco` `UseArrayEncodedStructs(true)` | Rust: **BYTE-EQUAL**；Go: SEMANTIC（定宽整数） |
| `mp-enum-h` | MP MapName + enum H | `map_name_default().with_option_repr(Null).with_enum_repr(MpEnumRepr::external_name())` | `rmp_serde::to_vec_named` + serde 默认外部标签 = H | 手写 H 分派（unit 裸名 / payload 单 entry map） | Rust: **BYTE-EQUAL**；Go: SEMANTIC（实测字节相同，但只承诺语义） |

> JSON 只承诺语义互解：字段顺序、转义、浮点文本都不保证字节一致（虽然当前
> `serde_json`/Go 实测与 denco 输出恰好相同）。
>
> Python peer 使用同一批 case 配置（`json-null` / `mp-mapname` / `mp-array` /
> `mp-enum-h`），只承诺 SEMANTIC；`stdlib json` 的空白/ensure_ascii 与
> `msgpack` 的整数宽度不影响语义判据。

---

## 6. 驱动选择

四种驱动都通过 D0 的 `abs_denco::driver` 现成 API 调用，协议与判据完全一致：

| 驱动 | bin | 设备 | 传输 | 取消路径 | 说明 |
| --- | --- | --- | --- | --- | --- |
| `driver::sync` | `demo_sync` | `std::io::Read/Write` | UDS + stdio | **无令牌**（D0 设计：靠设备读超时/信号） | 阻塞驱动；stdio 对照路径仅此驱动 |
| `driver::buffex` | `demo_buffex` | `SliceBuffRead`/`SliceBuffWrite`（内存） | UDS（先收整条再 sans-io 驱动） | 预先取消令牌 → `Cancelled` | 无 async runtime；`block_on` 驱动 |
| `driver::tokio` | `demo_tokio` | tokio UDS 读/写半部（按值） | UDS | 预先取消 + 20ms 后运行中取消 | must not `tokio::spawn`（future 非 Send） |
| `driver::compio` | `demo_compio` | compio UDS（按值） | UDS | 预先取消 + 静默 UDS 上运行中取消 | 必须在 compio runtime 内；`--self-check` 探测 io_uring；`--no-compio` 或自检失败时显式 SKIP |

- `run-all.sh` 的 compio 项在 `--no-compio` 或 `--self-check` 失败时打印
  `SKIP driver=compio ...（验收第 3 条 compio 项不通过）`，**不静默降级**；
- 取消自检：`demo_{buffex,tokio,compio} --cancel-demo --case json-null`；sync 无令牌
  因此该项显式 SKIP（不是失败）；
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

### 7.2 非 Rust 对端（P1/P2 起：入库工程）

**P2 已完成 Python**：源码在 [`peers/python/`](peers/python/)，由
`scripts/build-peers.sh` 构建（venv 可选，系统 `python3` 已有 msgpack 时回退）。
直接命令见 [`peers/python/README.md`](peers/python/README.md)；无需 `gen-peers.sh`。

**过渡中的旧路径**（P3–P5 会迁入 `peers/` 并删除生成器）：

| 语言 | 库 | 目录 | 构建/运行 |
| --- | --- | --- | --- |
| Go | `encoding/json` + `vmihailenco/msgpack v5` | `.tmp/demo-peers/go`（`gen-peers.sh` 生成） | `go build -o peer_go .`（`GOFLAGS=-mod=mod`；GOCACHE 指向 `.tmp`） |
| C++ | `nlohmann/json` + `msgpack-cxx` | `.tmp/demo-peers/cpp`（生成） | `g++ -std=c++20 -O2 -o peer_cpp main.cpp` |
| TS | Node ESM + `@msgpack/msgpack` | `.tmp/demo-peers/ts`（生成） | `node peer_ts.mjs`（旧 `interop-lab` node_modules 符号链接） |

新增/迁移语言时：

1. 在 `peers/<lang>/` 写源码 + 依赖清单 + README，**不再**用 heredoc；
2. 在 `scripts/build-peers.sh` 增加构建函数，输出 `READY peer=<lang>` 或
   `SKIP peer=<lang>（原因）`；源码编译错误必须是 `FAIL`；
3. 对端实现 §8 的 CLI 与协议（先写自己的编码 → 关闭写半部 → 读到 EOF → 校验 demo
   响应）；证据文件命名 `<peer>-request.bin` / `<peer>-response.bin`；
4. 在 `src/compat.rs` 的 `LangProfile` 与 `docs/MATRIX.md` 登记；
5. `run-all.sh` 的 `--peers` / `peer_cmd_for_` / `peer_ready_` 增加该语言。

旧生成目录可用 `scripts/gen-peers.sh --clean` 删除；P6 会移除该脚本。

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
  [--path <sock>] [--evidence <dir>]`；Rust 对端是 demo crate bin，Go/C++ 是生成
  的独立可执行，TS 用 `node peer_ts.mjs`，四者 CLI 完全一致；
- 证据：每个 case 的 request/response 原始字节 + 双方日志 +（按判据）`byte-equal.txt`。

---

## 9. 证据与判定

证据根目录：`denco/.tmp/demo-results/<run-id>/`

```text
<run-id>/
├── report.txt                     # run-id、drivers/peers/cases、逐条 PASS/FAIL/SKIP、汇总
├── build.log / gen-peers.log      # cargo 构建 / Go+C+++TS 对端生成日志
├── self-check/compio.log          # compio 运行时自检（io_uring/UDS）
├── cancel/<driver>/<driver>.log   # 取消路径自检日志（buffex/tokio/compio）
├── interop/matrix.log             # 可选：interop-lab 五语言文件矩阵（--matrix）
├── interop/results/               # 可选：五语言结果 + denco.{json,msgpack} 拷贝
├── <case>/<driver>-uds-<peer>/    # 四驱动 × 对端（Rust/Go/C++/TS）
│   ├── demo.log / peer.log        # 双方日志（各含一行 OK）
│   ├── <peer>-request.bin         # 对端 → denco 的原始字节
│   ├── <peer>-response.bin        # denco → 对端的原始字节
│   └── byte-equal.txt             # 仅 BYTE-EQUAL case：字节数 + hex + cmp 结果
└── <case>/sync-stdio-<peer>/ ...  # stdio 对照路径（仅 sync + Rust 对端）

`--all-peers` 时 peer 目录为 `serde_json`/`rmp_serde`/`go`/`cpp`/`ts`；可选矩阵的
中立校验脚本（已追加 `denco` 的 `verify.py` 副本）与 fixtures 符号链接也落在
`interop/` 下。
```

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

## 11. 最终状态与 handoff §2.D 验收自查（诚实报告）

最终证据（完整构建，基线 = D0 最终提交）：

| run-id | 命令 | 结果 |
| --- | --- | --- |
| `20261208-214226-4` | `run-all.sh`（P1/P2 后默认：Rust+Go+Python，四驱动 × 4 case） | **PASS=54 FAIL=0 SKIP=1**（SKIP=sync 取消项） |
| `20261208-213954-4` | `run-all.sh --peers python`（四驱动 × Python × 4 case） | **PASS=20 FAIL=0 SKIP=1** |
| `20261206-023823-673482` | `run-all.sh`（默认：Rust+Go，四驱动 + stdio + 取消自检，完整构建） | **PASS=38 FAIL=0 SKIP=1** |
| `20261206-023910-674337` | `run-all.sh --all-peers --matrix interop-lab`（+ C++/TS + 五语言矩阵，完整构建） | **PASS=71 FAIL=0 SKIP=1** |
| `20261206-024003-675804` | 同上 + `--strict`（SKIP→FAIL 的 CI 模式，完整构建） | **PASS=71 FAIL=0 SKIP=1** |

唯一 SKIP 是 sync 取消项（sync 驱动按 D0 设计无取消令牌，`--strict` 也不转 FAIL）。

handoff §2.D 五条验收标准逐条证据（映射 PLAN §6.2）：

1. **`cargo build/test` 在 workspace 内通过、不破坏核心边界**：
   `cargo build --workspace --offline` 通过；`cargo test --workspace --offline` =
   36 runs（32 个可执行 test target + 4 个 doctest target）/ 353 passed，日志 0 处
   `denco_demo` / `driver_`（demo 未新增/激活 test target）；核心 4 crate 的
   `Cargo.toml` 零改动（`git diff` 仅 `denco_demo/**` + 根 members 一行）。
2. **`run-all.sh` 一键跑通 + 双向语义 + 字节级证据**：默认 run PASS=38（四驱动 ×
   4 case × Rust/Go × UDS + stdio 对照），每个 case 落 request/response 原始字节；
   rmp-serde 三个 MP case 在**每种驱动**下逐字节 `cmp` 一致（13 份 byte-equal.txt）；
   Go/C++/TS 双向语义互解（`--all-peers`）；五语言文件矩阵 verify 6/6、反向 9/10+
   1 documented skip。
3. **四种驱动各至少 1 条实际跑通路径**：sync（UDS+stdio）、buffex（UDS 字节传输 +
   内存 sans-io 设备）、tokio（UDS）、compio（UDS + io_uring self-check）全部 PASS；
   buffex/tokio/compio 另有取消路径自检 PASS。
4. **JSON + MP struct + MP enum(H) 三类 + UDS 实测**：`json-null`、`mp-mapname`、
   `mp-array`、`mp-enum-h` 全 PASS；UDS 由 `mktemp` 短路径真实绑定，证据在
   `<run-id>/<case>/<driver>-uds-<peer>/`。
5. **文档说明每语言配置与不兼容项、不夸大**：本 README + `docs/MATRIX.md`
   （BYTE-EQUAL/SEMANTIC/UNSUPPORTED 逐条 + §4 不兼容项 16 条）+ `docs/PEER_PROTOCOL.md`
   已覆盖；未接入/不可跑组合均显式 SKIP 并写明原因。

**剩余风险 / 已知边界**：可选 peer 依赖本机工具链（g++/node/@msgpack/msgpack），
其它环境缺失时按 peer SKIP（`--strict` 则 FAIL）；interop-lab 目录不在仓库内，
缺失时矩阵 SKIP；`--matrix interop-lab` 反向 Go msgpack 有 1 条 documented skip
（int64 tag，见 MATRIX §4 #6）；C++/TS 的 MP 字节目前实测与 denco 相同但**只承诺
语义**（不升格为字节级判据）。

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
