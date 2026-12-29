# denco demo 互操作矩阵（case × 对端 × 驱动 × 判据）

> **状态：P6 完成（2026-12-08）**——七个语言对端全部入库到
> [`peers/`](../peers/)，经真实 UDS 协议参与矩阵；旧 `gen-peers.sh`、`prepare-interop.py`
> 与 `--matrix interop-lab` 已删除。本文件是**承诺边界**：只有表内标为
> PASS/BYTE-EQUAL/SEMANTIC 的组合才可对外宣称已实测；`UNSUPPORTED` 是默认配置下
> 不兼容（需适配层或避开），`TODO` 是尚未接入。
>
> 全量主证据：`denco/.tmp/demo-results/20261209-000527-1853346/`
> （`--all-peers`，完整构建）——**PASS=116 FAIL=0 SKIP=3**；3 个 SKIP 是
> sync / tokio / compio 无令牌驱动的取消自检（token 取消只由 buffex 演示，
> `--strict` 下也不转 FAIL）。

---

## 0. 当前状态（P6，2026-12-08）

- 对端：Rust `serde_json` / `rmp-serde`（crate bin）+ Go / C++ / C# / Java /
  TypeScript / Python（`peers/<lang>/` 独立工程，`scripts/build-peers.sh` 构建）；
- 驱动：`sync`（UDS + stdio 对照）、`buffex`（sans-io 内存设备、UDS 传输）、
  `tokio`（UDS）、`compio`（UDS，含 io_uring `--self-check`）；
- case：`json-null` / `mp-mapname` / `mp-array` / `mp-enum-h`；
- 结果构成：4 驱动 × 4 case × 7 peer = **112 条 UDS PASS**；sync stdio 对照 2 条；
  取消路径自检 1 条（buffex）；compio self-check 1 条 → **PASS=116**；SKIP=3
  （sync / tokio / compio 无令牌取消项）；
- 判据：**只有 Rust `rmp-serde` 的 MP 三个 case 承诺 BYTE-EQUAL**；JSON 与全部非 Rust
  对端一律 SEMANTIC；
- 字节判据由 `demo_peer_matrix`（`src/compat.rs` 的 TSV）驱动，`run-all.sh` 不再手写
  第二份「哪些 case 承诺字节一致」的表。

### 0.1 各语言实测（四驱动一致；request → response 字节数）

| case | Rust `serde_json` | Rust `rmp-serde` | Go | C++ | C# | Java | TS | Python |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `json-null` | 137↔137 SEMANTIC | — | 137↔137 SEMANTIC | 137↔137 SEMANTIC | 146↔137 SEMANTIC | 137↔137 SEMANTIC | 137↔137 SEMANTIC | 137↔137 SEMANTIC |
| `mp-mapname` | — | 101↔101 **BYTE-EQUAL** | 117↔101 SEMANTIC | 101↔101 SEMANTIC | 101↔101 SEMANTIC | 101↔101 SEMANTIC | 101↔101 SEMANTIC | 101↔101 SEMANTIC |
| `mp-array` | — | 53↔53 **BYTE-EQUAL** | 69↔53 SEMANTIC | 53↔53 SEMANTIC | 53↔53 SEMANTIC | 53↔53 SEMANTIC | 53↔53 SEMANTIC | 53↔53 SEMANTIC |
| `mp-enum-h` | — | 52↔52 **BYTE-EQUAL** | 52↔52 SEMANTIC | 52↔52 SEMANTIC | 52↔52 SEMANTIC | 52↔52 SEMANTIC | 52↔52 SEMANTIC | 52↔52 SEMANTIC |

说明：

- C# JSON 请求 146 B 是 `System.Text.Json` 默认把中文转义成 `\uXXXX`（6 字符/汉字）；
  只影响文本，判据仍是 SEMANTIC（denco 解码后逐字段校验）。
- Go MP 的 117/69 B 是 `uint64` 字段的**定宽** `0xcf` 造成的；denco 回写最小编码
  （101/53 B），语义一致。见 §4 #6。
- 多个非 Rust 对端本次实测与 denco 字节完全相同（101/53/52 B），但这只是库策略的
  观察值，**不升级为契约**：只有 Rust `rmp-serde` 写 BYTE-EQUAL。
- Python / Java / C# / C++ / TS 的 MP 整数宽度均已实测为无符号最小表示（见各
  `peers/<lang>/README.md`），因此 denco `u64` 解码可直接解。

---

## 1. 判定分级

| 判据 | 含义 | 证据 |
| --- | --- | --- |
| **BYTE-EQUAL** | 对端编码字节与 denco 编码字节**逐字节**相同 | `cmp <peer>-request.bin <peer>-response.bin` + `byte-equal.txt` |
| **SEMANTIC** | 双方各自解码后逐字段与 canonical 语义相同（不承诺字节） | 双方 `OK` 日志 + demo/对端逐字段校验 |
| **SKIP** | 环境/实现缺失，显式打印并计入汇总（不静默降级） | `report.txt` 的 SKIP 行 |
| **UNSUPPORTED** | 默认配置下不兼容，须适配层或避开 | 见 §4 不兼容项 |
| **TODO** | 计划中、尚未接入 | 本文与 README 状态 |

`run-all.sh` 退出码：任一 FAIL → 1；SKIP 不致命（汇总列出）；参数错误 → 2。
`--strict`（CI 模式）下 SKIP → FAIL；唯一例外是「sync 驱动无取消令牌」这条
**按设计**的 SKIP（`skip_by_design_`，不转 FAIL）。

---

## 2. 驱动覆盖（P6 主证据 `20261208-220433-1824321`）

| 驱动 | bin | 设备/路径 | 状态 | 备注 |
| --- | --- | --- | --- | --- |
| `driver::sync` | `demo_sync` | 阻塞 UDS + stdio | **已跑通** | 4 case × 7 peer × UDS + 2 条 stdio；取消项 SKIP（无令牌） |
| `driver::buffex` | `demo_buffex` | `SliceBuffRead/Write` 内存设备（compio runtime 内 `block_on`） | **已跑通** | UDS 收整条后 sans-io 驱动；取消自检 PASS |
| `driver::tokio` | `demo_tokio` | tokio UDS 读/写半部（按值传入） | **已跑通** | 4 case × 7 peer × UDS；取消自检 PASS（预先 + 运行中） |
| `driver::compio` | `demo_compio` | compio UDS（按值传入，runtime 内） | **已跑通** | 4 case × 7 peer × UDS；`--self-check` PASS；取消自检 PASS |

- `run-all.sh` 在 `--no-compio` 或 compio `--self-check` 失败时显式打印
  `SKIP driver=compio ...（验收第 3 条 compio 项不通过）`，不静默降级；
- 取消路径：buffex（预先取消）1 条 PASS；sync 按 D0 设计无取消令牌，tokio /
  compio 是普通 `async fn`（取消靠 drop future），三者显式 SKIP
  （`--strict` 下也不转 FAIL）；
- 每种驱动 × 每个 case × 每个可用对端各跑一遍，证据目录
  `<case>/<driver>-uds-<peer>/`；BYTE-EQUAL case 附 `byte-equal.txt`（本次 13 份：
  4 驱动 × 3 MP case × Rust，加 1 条 stdio）。

### 2.1 可选/计划 case（尚未实现，不得宣称支持）

| case | 说明 | 状态 |
| --- | --- | --- |
| `json-absent` | `JsonFormatConfig::compact_default()`（`OptionRepr::Absent`）；缺字段即 None | TODO |
| `json-skip` | `unknown:Skip, duplicate:Last`；对端多发未知字段/重复 key | TODO |
| `mp-enum-namearray` | `MpEnumRepr::name_array()`（`["V", payload]`，与 denco JSON enum 同构） | TODO |
| `mp-enum-auto` | `MpEnumRepr::auto()` 仅解码混合输入（H/NameArray/IndexMin） | TODO |
| `mp-enum-index` | `MpEnumRepr::index_min()` + `#[denco(tag=N)]`（需两端约定索引） | TODO |
| `mp-maptag` | `map_tag_default()` + FNV 固定宽度整数 key（denco 私有布局） | TODO（仅 demo 自证；无默认对端） |
| `scalars` | u128/i128/bin/Vec<u8>/NaN 边界演示 | TODO（UNSUPPORTED 项见 §4） |

---

## 3. 对端/语言覆盖（P6）

| 语言 | JSON | MP struct MapName | MP struct Array | MP enum H | 交互方式 |
| --- | --- | --- | --- | --- | --- |
| Rust `serde_json` | ✅ SEMANTIC | — | — | — | crate bin；UDS + stdio |
| Rust `rmp-serde` | — | ✅ **BYTE-EQUAL** | ✅ **BYTE-EQUAL** | ✅ **BYTE-EQUAL** | crate bin；UDS + stdio |
| Go `encoding/json` + `vmihailenco v5` | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC（手写分派） | **入库 `peers/go/`**；`build-peers.sh`；UDS |
| C++ `nlohmann/json` + `msgpack-cxx` | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC（手写分派） | **入库 `peers/cpp/`**；CMake/`g++`；UDS |
| C# `System.Text.Json` + `MessagePack-CSharp` | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC（手写分派） | **入库 `peers/csharp/`**；`dotnet build`；UDS |
| Java Jackson + `msgpack-core` | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC（手写分派） | **入库 `peers/java/`**；`mvn package`；UDS |
| TS/Node 原生 `JSON` + `@msgpack/msgpack` | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC（手写分派） | **入库 `peers/typescript/`**；`npm ci && npm run build`；UDS |
| Python `json` + `msgpack` | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC（手写分派） | **入库 `peers/python/`**；venv/系统 python3；UDS |

每个 `peers/<lang>/` 都有自己的依赖清单、README 与**不经过 `run-all.sh`** 的直接
构建/运行命令（验收要求可直接复制执行）。

### 3.1 已移除的旧矩阵

| 旧路径 | 处理 |
| --- | --- |
| `scripts/gen-peers.sh`（源码 heredoc） | **已删除**；源码入库到 `peers/{go,cpp,typescript}/` |
| `.tmp/demo-peers/{go,cpp,ts}` 生成物 | 不再使用（构建产物改到 `.tmp/demo-peers/bin/`） |
| `scripts/prepare-interop.py` + `--matrix interop-lab` | **已删除**；C#/Java 改为真实协议 peer |
| `src/interop.rs` + `demo_interop` bin | **已删除**；不再依赖仓库外 `.tmp/interop-lab` |
| 复用 `.tmp/interop-lab/ts/node_modules` | 改为 `peers/typescript/` 自己的 `package-lock.json` |

当前矩阵只依赖仓库内源码 + 本机工具链；缺工具链时按 peer 显式 SKIP。

---

## 4. 不兼容项（默认配置下，逐条）

> 这些项**没有**在表中承诺互通；demo 的数据模型与配置已避开或降级处理。

| # | 项 | denco 现状 | 对端常见默认 | 判定 | demo 处理 |
| --- | --- | --- | --- | --- | --- |
| 1 | JSON bytes | `Vec<u8>` → 数字数组 | Go/C#/Java base64 字符串；TS `Uint8Array` → 下标对象；serde_json 数字数组 | **UNSUPPORTED**（默认） | 模型不含 `Vec<u8>`；二进制建议走 MP `bin`；需对端自定义转换器 |
| 2 | 128 位整数 | JSON 十进制精确；MP `bin16(16)` BE | 仅 rmp-serde 的 `u128/i128` 同形；Go/C#/C++/TS/Java 无原生 128 位 | **部分**（仅 Rust 对端） | 本 demo 不用 128 位；MATRIX/README 标注 |
| 3 | Date/time/ext | 无时间类型、无 ext 抽象 | C#/Go/TS 默认 timestamp ext(-1)；Java 数字；Newtonsoft/ISO 字符串 | **UNSUPPORTED** | 模型用 `u64`/`String` 显式约定，无时间字段 |
| 4 | NaN/±Inf（JSON） | 编码报 `UnsupportedFloat` | serde_json/nlohmann/JSON.stringify → `null`；Go 报错 | **UNSUPPORTED**（JSON） | JSON 不使用非有限浮点；MP 无此限制 |
| 5 | `MapTag` 布局 | 私有：`FNV-1a32(name)&mask` 固定宽度整数 key（u16/u32） | 无库默认对应；C# `[Key(int)]` 是数组索引不是 map key | **UNSUPPORTED**（默认） | 不放进跨语言矩阵；仅 demo 自证（TODO case） |
| 6 | 对端有符号/定宽整数 | MP `u64` 解码**只接受** fixint/uint8/16/32/64 无符号 tag；`int8/16/32/64` 与负 fixint 报 `InvalidTag` | vmihailenco 对 `int64` 字段默认写 `int64` tag（`0xd3`），对 `uint64` 写 `0xcf`（定宽）；其余库实测正数均写无符号最小表示 | **适配**：Go 用 `uint64` 字段可语义互解；`int64` 字段反向不可解 | 六个语言的整数策略各自在 README 记录并实测；Go 仍需定宽 `0xcf` → 只承诺 SEMANTIC |
| 7 | `u64 > 2^53` 经 JS | 精确十进制 | TS/JS `number` = IEEE754 double，丢精度；`BigInt` 直接 TypeError | **UNSUPPORTED**（TS/JS） | TS 只演示安全整数；本 demo 不含大 u64 |
| 8 | JSON enum | 固定 2 元数组 `["V", payload]`，unit payload `null` | serde 外部标签 `{"V": payload}`/`"V"`；C#/Go/Java/TS 常为整数/字符串 | **UNSUPPORTED**（JSON enum 不做跨语言） | 本 demo 的 enum 只在 MP 做（H/NameArray 等）；文档标注 |
| 9 | `rmp-serde` 的 `Vec<u8>` | MP `bin` | rmp-serde 默认把 `Vec<u8>` 编成数字数组 | **适配** | Rust peer 若含 bytes 需 `serde_bytes` 或 `with_bytes(ForceAll)`；当前模型无 bytes |
| 10 | Go JSON `[]byte` | denco 数字数组 | Go `[]byte` → base64 字符串 | **UNSUPPORTED**（默认） | 同 #1；模型无 bytes |
| 11 | Jackson 未知字段 | `unknown:Error`（与 Jackson 严格一致） | Jackson 默认 `FAIL_ON_UNKNOWN_PROPERTIES=true`（比很多库严） | **注意**（方向约束） | denco 编码不能给 Jackson 多发字段；固定 schema；反向按需 `Skip` |
| 12 | C++ nlohmann 对象 key 排序 | 编码按字段声明顺序 | `std::map` 字典序（`dump` 后顺序不同）、NaN/Inf→null | **SEMANTIC only** | JSON 只承诺语义；不做 C++ JSON 字节比较 |
| 13 | JSON 数字文本 | Rust `Display` 最短往返、不用指数（如 `1e100` 写 100 位十进制） | 各库 ryu/Grisu 文本可能不同 | **SEMANTIC only** | JSON 判据只到语义，不做字节比较 |
| 14 | MP `Bare` payload / `Skip` | `wrap=Bare` payload variant 是「标识 + payload」两个 MP 值，非自定界；`UnknownPolicy::Skip` 只能跳一个值 | — | **UNSUPPORTED 组合** | 本 demo 不使用 `Bare` 与 `Skip` 组合（见 `mp_denco` 配置文档） |
| 15 | enum 默认表示差异 | 默认 MP enum 是 `{Array2, Tagged, Null}`（`[u16 tag, nil]`），私有 tag | rmp-serde 默认 H；其它语言整数/字符串 | **UNSUPPORTED**（默认 tag 表示） | 跨语言只用 H（`external_name()`）等显式配置；默认 tag 仅 denco 内部 |
| 16 | JSON 字段顺序 | 编码按声明顺序 | 多为声明顺序但对象无序；对端解码不依赖顺序（denco `order:Any`） | **SEMANTIC only** | JSON 判据只到语义 |

> **§4 #6 的跟踪**：对端有符号整数 tag 兼容缺口的方案讨论与定稿见
> [issue #2](https://github.com/ljsnogard/denco.rs/issues/2)（L1 标识位读宽松 / L2 负 tag /
> struct 数值字段策略）；本表只记录现状与 demo 的处理方式。

---

## 5. 证据与复现

```bash
cd /root/projects/me.noli/old-cantare/denco
crates/denco_demo/scripts/run-all.sh --all-peers          # 七语言 × 四驱动 × 4 case（完整构建）
crates/denco_demo/scripts/run-all.sh                      # 默认 rust,go,python
crates/denco_demo/scripts/run-all.sh --no-build           # 复用 .tmp 下已有二进制/peer 产物
crates/denco_demo/scripts/run-all.sh --peers rust         # 只 Rust
crates/denco_demo/scripts/build-peers.sh go java          # 只构建指定 peer
crates/denco_demo/scripts/run-all.sh --cases mp-array,mp-enum-h
```

证据目录：`denco/.tmp/demo-results/<run-id>/`；报告 `report.txt` 内逐条 PASS/FAIL/SKIP、
`peers_ready` 与 `rust_byte_equal_cases`（判据来自 `demo_peer_matrix`）。字节级证据：
`<case>/<driver>-uds-<peer>/byte-equal.txt`（request/response 字节数、前 64 B hex、
`cmp: equal`）。各语言构建日志：`<run-id>/build/<lang>.log`。

已知证据轮次：

| run-id | 内容 | 结果 |
| --- | --- | --- |
| `20261209-000527-1853346` | **当前主证据**：`--all-peers`（tokio / compio 去令牌后；四驱动 × 4 case × 七语言 × UDS + stdio + buffex 取消自检 + compio self-check） | **PASS=116 FAIL=0 SKIP=3** |
| `20261208-220433-1824321` | P6 主证据（tokio / compio 仍带令牌） | PASS=118 FAIL=0 SKIP=1（历史） |
| `20261208-214226-4` | P1/P2 默认矩阵（Rust+Go+Python，四驱动 × 4 case） | PASS=54 FAIL=0 SKIP=1 |
| `20261208-213954-4` | P2 Python 单独（四驱动 × 4 case） | PASS=20 FAIL=0 SKIP=1 |
| `20261206-023910-674337` | 旧 CP3 主证据（`--all-peers --matrix interop-lab`） | PASS=71 FAIL=0 SKIP=1（历史） |
| `20261206-023823-673482` | 旧 CP3 默认矩阵（Rust+Go） | PASS=38 FAIL=0 SKIP=1（历史） |

---

## 6. 更新记录

- 2026-12-06（S6）：新增 Go 对端，`run-all.sh` 默认 `--peers rust,go`，补本矩阵与
  PEER_PROTOCOL/README 骨架；记录 Go `int64` tag 与 denco `u64` 解码的兼容边界（§4 #6）。
- 2026-12-06（CP2）：接入 buffex/tokio/compio 三驱动 bin 与取消自检、compio
  `--self-check`；四驱动全部跑通（旧证据 PASS=38）。
- 2026-12-06（CP3）：新增 C++/TS 对端（heredoc 生成）与 interop-lab 五语言文件矩阵；
  `--all-peers` 与 `--matrix interop-lab`（旧证据 PASS=71）。
- 2026-12-08（P1/P2）：Rust 入口迁移到 `encoder_with_ctx` / `decoder_with_ctx`；
  Python peer 入库；默认矩阵改 Rust+Go+Python（PASS=54）。
- 2026-12-08（P6）：**多语言重写完成**——Go/C++/TS 从 heredoc 迁入 `peers/`，C#/Java
  从 `.tmp/interop-lab` 迁入为真实协议 peer；删除 `gen-peers.sh`、`prepare-interop.py`、
  `demo_interop`/`interop.rs` 与 `--matrix interop-lab`；`run-all.sh` 的字节判据改由
  `demo_peer_matrix`（`compat.rs`）驱动；全量 `--all-peers`
  **PASS=116 FAIL=0 SKIP=3**（`20261209-000527-1853346`）。
- 2026-12-09：tokio / smol / compio 三个异步驱动去掉 `gen_mcf2` 与取消令牌，改为
  普通 `async fn`（stable 可用）；只有 `driver-buffex` 保留 token 取消并隐含
  `nightly` feature。demo 的取消自检因此只剩 buffex，sync / tokio / compio 三项
  按设计 SKIP（PASS 118 → 116，SKIP 1 → 3）。
- 未完成/不做：默认矩阵不依赖可选工具链；sync 取消项按设计 SKIP；§2.1 的 TODO case
  未实现，未在本表宣称支持。
