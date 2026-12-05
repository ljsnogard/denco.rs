# denco v0.2 跨语言 JSON / MessagePack 互操作 demo

本 crate（`denco_demo`，`publish = false`）演示**如何用 denco v0.2 的配置与各语言主流
JSON / MessagePack 库按同一份 wire 约定双向互操作**。它不引入新协议：编解码全部由
denco 的 derive 用户入口 + 格式 wrapper 完成，IO 推进全部交给 `abs_denco::driver`
（D0 驱动层），对端只是「真实用户」写法的最小进程。

> 当前状态（CP2 检查点）：**四种驱动全部接入**——`driver::sync`（UDS + stdio）、
> `driver::buffex`（sans-io 内存设备，UDS 收整条后驱动）、`driver::tokio`（UDS）、
> `driver::compio`（UDS；不可用或 `--no-compio` 时显式 SKIP）；对端为
> **Rust `serde_json` / `rmp-serde` + Go（encoding/json + vmihailenco/msgpack v5）**；
> 另有 buffex/tokio/compio 三条取消路径自检与 compio 运行时自检。
> C++/TS 可选对端、interop-lab 文件矩阵与最终文档数字在 CP3 收口。
> **未接入的组合不得在文档/汇报中宣称已支持。**

---

## 1. 目录结构

```text
denco_demo/
├── Cargo.toml                 # publish=false；driver 是**非默认** feature（见 §3）
├── README.md                  # 本文件
├── docs/
│   ├── PEER_PROTOCOL.md       # UDS/stdio 协议、时序、EOF 边界、退出码
│   └── MATRIX.md              # case × 对端 × 驱动的判据矩阵 + 不兼容项
├── fixtures/canonical.json    # canonical 语义值（与 interop-lab 同构，复用文件矩阵）
├── src/
│   ├── lib.rs                 # 逐项导出（无 `*`）
│   ├── model.rs               # Record/Meta（canonical）+ Batch/Kind（enum 四形态）
│   ├── config.rs              # case 表 → denco 配置的唯一映射 + 字节级判据
│   ├── cli.rs                 # demo/peer 统一命令行
│   ├── transport.rs           # UDS / stdio 设备与生命周期
│   ├── protocol.rs            # demo 服务端：四驱动 × 解码 → 校验 → 编码回写
│   ├── checks.rs              # 取消路径自检（buffex/tokio/compio）+ compio 运行时自检
│   ├── peers.rs               # Rust serde_json / rmp-serde 对端
│   └── bin/
│       ├── demo_sync.rs       # 同步驱动服务端（abs_denco::driver::sync）
│       ├── demo_buffex.rs     # sans-io 内存设备服务端（driver::buffex）
│       ├── demo_tokio.rs      # tokio UDS 服务端（driver::tokio）
│       ├── demo_compio.rs     # compio UDS 服务端（driver::compio）
│       ├── peer_serde_json.rs # Rust JSON 对端
│       └── peer_rmp_serde.rs  # Rust MessagePack 对端
└── scripts/
    ├── run-all.sh             # 一键编排：构建、逐 case 起进程、判定、证据落盘
    └── gen-peers.sh           # heredoc 生成非 Rust 对端到 denco/.tmp/demo-peers/（不入库）
```

设计口径（handoff §2.D）：**对端工程不入库**。仓库只提交脚本（heredoc 内含 Go 源码）、
文档与 fixtures；生成出的 Go 工程、二进制、运行证据全部落在 `denco/.tmp/`（被
`.gitignore` 的 `**/.tmp` 忽略），可随时删除重建。

---

## 2. 前置条件

| 依赖 | 版本/说明 | 用途 |
| --- | --- | --- |
| Rust nightly | 1.102 左右；`driver` feature 的依赖（gen_mcf2/abs_buff）需要 nightly | demo 与对端 |
| Go | 1.24+；`github.com/vmihailenco/msgpack/v5 v5.4.1` 需已在模块缓存（interop-lab 已拉取） | 必跑第二语言对端 |
| Linux UDS | `std::os::unix::net` / `tokio` / `compio` 都走 Unix domain socket | 传输 |
| 常用工具 | `mktemp` / `timeout` / `cmp` / `xxd` / `mkfifo` | `run-all.sh` |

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

# 默认跑四种驱动 × Rust+Go 对端 × 全部 case（UDS）+ sync 的 stdio 对照 + 取消自检
denco_demo/scripts/run-all.sh

# 只跑某个/某几个驱动、对端或 case
denco_demo/scripts/run-all.sh --drivers sync,buffex
denco_demo/scripts/run-all.sh --drivers tokio,compio --peers rust,go
denco_demo/scripts/run-all.sh --peers rust
denco_demo/scripts/run-all.sh --peers rust,go --cases mp-array,mp-enum-h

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

### 7.2 非 Rust 对端（不入库，heredoc 生成）

1. 在 `scripts/gen-peers.sh` 中用 `cat > "$OUT/<lang>/..." <<'EOF'` 写对端源码与
   依赖清单（如 `go.mod`/`go.sum`），输出固定落到 `denco/.tmp/demo-peers/<lang>`；
2. 对端实现 §8 的 CLI 与协议（先写自己的编码 → 关闭写半部 → 读到 EOF → 校验 demo
   响应）；证据文件命名 `<peer>-request.bin` / `<peer>-response.bin`；
3. `run-all.sh` 中登记语言名、构建命令与 case 映射；
4. 更新 `docs/MATRIX.md`（含不兼容项，例如 Go 的定宽整数/uint64 要求）。

生成目录可用 `scripts/gen-peers.sh --clean` 删除，重新生成不影响仓库状态。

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
  [--path <sock>] [--evidence <dir>]`；
- 证据：每个 case 的 request/response 原始字节 + 双方日志 +（按判据）`byte-equal.txt`。

---

## 9. 证据与判定

证据根目录：`denco/.tmp/demo-results/<run-id>/`

```text
<run-id>/
├── report.txt                     # run-id、drivers/peers/cases、逐条 PASS/FAIL/SKIP、汇总
├── build.log / gen-peers.log      # cargo 构建 / Go 对端生成日志
├── self-check/compio.log          # compio 运行时自检（io_uring/UDS）
├── cancel/<driver>/<driver>.log   # 取消路径自检日志（buffex/tokio/compio）
├── <case>/<driver>-uds-<peer>/    # 四驱动 × Rust/Go 对端
│   ├── demo.log / peer.log        # 双方日志（各含一行 OK）
│   ├── <peer>-request.bin         # 对端 → denco 的原始字节
│   ├── <peer>-response.bin        # denco → 对端的原始字节
│   └── byte-equal.txt             # 仅 BYTE-EQUAL case：字节数 + hex + cmp 结果
└── <case>/sync-stdio-<peer>/ ...  # stdio 对照路径（仅 sync + Rust 对端）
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

## 11. 当前状态与未满足项（诚实报告）

- 已实测（S6 证据 run `20261206-021610-634292`，完整构建）：
  `PASS=10 FAIL=0 SKIP=1`；Rust + Go 对端 × 4 个 case × UDS 全 PASS，
  Rust 对端 stdio 对照 2 条 PASS；rmp-serde 三个 MP case 逐字节一致；Go 四个 case
  双向语义互解（mapname 117B→101B、array 69B→53B 为定宽/最小编码差异；enum H
  与 JSON 实测字节恰好一致，但只承诺语义）。
  > 构建时工作树含并行 D0 驱动返工（abs_denco driver 层独立实现中）；demo 只调用
  > `driver::sync`，不受影响。D0 定稿后的 CP2/CP3 会重跑完整构建并更新证据；
  > 另有 `--no-build` 复核轮 `20261206-021427-630416`，结论相同。
- 已实测（CP2 证据 run `20261206-022752-662070`，完整构建；基线为 D0 最终提交
  `04050d4`，demo 只调 `abs_denco::driver` 最终 API）：
  **PASS=38 FAIL=0 SKIP=1**；四种驱动 × 4 case × Rust/Go 对端 = 32 条 UDS PASS，
  sync stdio 对照 2 条 PASS，取消自检 3 条 PASS（buffex/tokio/compio），
  compio 运行时自检 1 条 PASS；rmp-serde 三个 MP case 在**每种驱动**下逐字节一致
  （12 份 `byte-equal.txt`）。SKIP 为 sync 取消项（sync 驱动无取消令牌）。
  > D0 返工已完成（`3f312e0` CP1 + `04050d4` CP2，最终 API 无 `InitError`）；
  > CP3 只补 C++/TS 可选对端、interop-lab 矩阵与最终文档数字。
- **已满足**：handoff §2.D 验收第 3 条「四种驱动各至少 1 条实际跑通路径」——
  sync（UDS+stdio）/ buffex（UDS 传输 + 内存设备）/ tokio（UDS）/ compio（UDS）。
- 未完成：可选矩阵（interop-lab 五语言文件级）与 C++/TS 可选 peer 在 CP3 接入。
