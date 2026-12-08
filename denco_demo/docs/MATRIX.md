# denco demo 互操作矩阵（case × 对端 × 驱动 × 判据）

> **2026-12-08 重写计划**：本文件记录的是旧 CP3 基线；新的多语言（含 Python）
> 显式 peer 工程与迁移阶段见
> [`../../dev-notes/2026-12-08-demo-multilang-rebuild.md`](../../dev-notes/2026-12-08-demo-multilang-rebuild.md)。
> 在计划完成前，旧结果仅作历史参考；未实际重跑的组合不得当作当前承诺。


本文件是**承诺边界**：只有表内标为 PASS/BYTE-EQUAL/SEMANTIC 的组合才可对外宣称已实测；
`UNSUPPORTED` 是默认配置下不兼容（需适配层或避开），`TODO` 是尚未接入。

状态：**P1/P2 已落地**（Rust 入口迁移 + 入库 Python peer）；下方 CP3 表是旧基线，
Go/C++/TS 仍过渡、C#/Java 尚未入库，P3–P6 重跑后替换。当前矩阵以 §0 为准。

---

## 0. P1/P2 当前状态（2026-12-08）

- Rust 服务端/`interop` 已迁移到 `TrEncode::encoder_with_ctx` /
  `TrDecode::decoder_with_ctx`；`config.rs` 的字节判据统一走 `compat.rs` 的 Rust
  profile。
- Python peer 已入库：[`peers/python/`](../peers/python/)；`build-peers.sh` 构建，
  参与真实 UDS 协议（不是外部文件校验器）。
- 默认矩阵改为 Rust + Go + Python：四种驱动 × 4 case = **PASS=54 FAIL=0 SKIP=1**
  （证据 `20261208-214226-4`；SKIP 为 sync 无取消令牌的按设计 SKIP）。
- Python 单独四驱动 × 4 case：**PASS=20 FAIL=0 SKIP=1**（`20261208-213954-4`）。
- 本文件下方 CP3 表仍描述旧基线；Go/C++/TS 仍是 `gen-peers.sh` 过渡，C#/Java
  仍只在旧 `.tmp/interop-lab`，P3–P6 会迁入/重跑并替换。

### 0.1 Python（P2）

| case | Python 编码 | denco 配置 | 判据 | 结果 |
| --- | --- | --- | --- | --- |
| `json-null` | `json.dumps(dict)`，`None -> null` | JSON `Any/Error/Error/Null` | SEMANTIC | **PASS** |
| `mp-mapname` | `msgpack.packb(dict, use_bin_type=True)` | MP `MapName` + `Null` | SEMANTIC | **PASS** |
| `mp-array` | `msgpack.packb(list)`，字段顺序固定 | MP `array_default()` | SEMANTIC | **PASS** |
| `mp-enum-h` | 手写 `BATCH`：unit 裸名 / payload 单 entry map | MP `external_name()` | SEMANTIC | **PASS** |

Python 不承诺 BYTE-EQUAL；`json.dumps` 的空白/`ensure_ascii`、`msgpack` 的整数宽度
都只影响字节，不影响语义判据。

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

## 2. 当前已覆盖（CP3 最终，完整构建，基线 = D0 最终提交 `04050d4`）

> 最终主证据（`--all-peers --matrix interop-lab`，含 C++/TS 与五语言矩阵）：
> **PASS=71 FAIL=0 SKIP=1**；默认矩阵（Rust+Go+四驱动）**PASS=38 FAIL=0 SKIP=1**。
> 四驱动 × 4 case × Rust/Go = 32 条 UDS PASS；`--all-peers` 再加 C++/TS 各 16 条
> UDS PASS（共 64 条 UDS）；sync stdio 对照 2 条；取消自检 3 条；compio
> self-check 1 条；interop-lab 矩阵 1 条 PASS。唯一 SKIP = sync 取消项（无令牌）。
> 最终 API 无 `InitError`/`DriverError::Init`，`driver-tokio`/`driver-compio` 不再
> 隐含 `driver-buffex`；demo 用 umbrella `driver` 一次全开（见 README §12）。

### 2.1 case × 对端（对**全部四个驱动**成立）

> 下表的判据对 `sync`/`buffex`/`tokio`/`compio` 四种驱动**分别实测**（CP2 证据：
> 每种驱动 × 3 个 MP case × rmp-serde 都落一份 `byte-equal.txt`，共 12 份 + stdio
> 1 份）。传输列写 `UDS` 即四驱动都跑过；`stdio` 仅同步驱动支持。

| case | 传输 | 对端 | 对端表示 | denco 配置 | 判据 | 结果 |
| --- | --- | --- | --- | --- | --- | --- |
| `json-null` | UDS | Rust `serde_json` | object、`None→null` | JSON `{order:Any, unknown:Error, duplicate:Error, option_repr:Null}` | SEMANTIC | **PASS**（137 B↔137 B） |
| `json-null` | UDS | Go `encoding/json` | object、`*string` nil→null | 同上 | SEMANTIC | **PASS**（137 B↔137 B） |
| `json-null` | stdio | Rust `serde_json` | 同上 | 同上 | SEMANTIC | **PASS**（对照路径） |
| `mp-mapname` | UDS | Rust `rmp-serde` | `to_vec_named`（map + str key，最小整数） | `map_name_default().with_option_repr(Null)` | **BYTE-EQUAL** | **PASS**（101 B 逐字节一致） |
| `mp-mapname` | UDS | Go `vmihailenco/msgpack v5` | 默认 struct→map，`uint64` 定宽（0xcf） | 同上 | SEMANTIC | **PASS**（117 B→101 B，定宽 vs 最小整数） |
| `mp-array` | UDS | Rust `rmp-serde` | `to_vec`（位置数组，最小整数） | `array_default()`（默认 Null） | **BYTE-EQUAL** | **PASS**（53 B 逐字节一致） |
| `mp-array` | UDS | Go `vmihailenco` | `UseArrayEncodedStructs(true)`，`uint64` 定宽 | 同上 | SEMANTIC | **PASS**（69 B→53 B） |
| `mp-array` | stdio | Rust `rmp-serde` | 同上 | 同上 | **BYTE-EQUAL** | **PASS**（对照路径） |
| `mp-enum-h` | UDS | Rust `rmp-serde` | serde 默认外部标签 = H（unit 裸名 / payload 单 entry map） | `map_name_default().with_option_repr(Null).with_enum_repr(MpEnumRepr::external_name())` | **BYTE-EQUAL** | **PASS**（52 B；与 `mp_denco/tests/fixtures/enum/h/batch.msgpack` 同字节） |
| `mp-enum-h` | UDS | Go 手写 H 分派 | 同 H（手拼 wire） | 同上 | SEMANTIC | **PASS**（52 B↔52 B，实测字节相同但只承诺语义） |
| `json-null` | UDS | C++ `nlohmann/json` | object、显式 `null` | 同上 | SEMANTIC | **PASS**（137 B↔137 B） |
| `json-null` | UDS | TS 原生 `JSON` | object、`null` | 同上 | SEMANTIC | **PASS**（137 B↔137 B） |
| `mp-mapname` | UDS | C++ `msgpack-cxx` | `MSGPACK_DEFINE_MAP`（str key map） | `map_name_default().with_option_repr(Null)` | SEMANTIC | **PASS**（101 B↔101 B，实测字节相同但只承诺语义） |
| `mp-mapname` | UDS | TS `@msgpack/msgpack` | object → map（默认） | 同上 | SEMANTIC | **PASS**（101 B↔101 B） |
| `mp-array` | UDS | C++ `msgpack-cxx` | `MSGPACK_DEFINE`（位置数组） | `array_default()` | SEMANTIC | **PASS**（53 B↔53 B） |
| `mp-array` | UDS | TS `@msgpack/msgpack` | 手写位置数组 | 同上 | SEMANTIC | **PASS**（53 B↔53 B） |
| `mp-enum-h` | UDS | C++ 手写 H 分派 | H（`msgpack::packer` 手拼） | `external_name()` | SEMANTIC | **PASS**（52 B↔52 B） |
| `mp-enum-h` | UDS | TS 手写 H 分派 | H（`@msgpack/msgpack` 编码单 entry object） | 同上 | SEMANTIC | **PASS**（52 B↔52 B） |

SSOT（唯一事实来源）：`src/config.rs` 的 `config_for_`（编码/解码共用同一配置）与
`byte_equal_required_`（字节级判据）；`run-all.sh` 的 `byte_equal_required_` 与之保持一致。

### 2.2 驱动覆盖（handoff §2.D 验收第 3 条：**已满足**）

| 驱动 | bin | 设备/路径 | 状态 | 备注 |
| --- | --- | --- | --- | --- |
| `driver::sync` | `demo_sync` | 阻塞 UDS + stdio | **已跑通** | 4 case × Rust/Go × UDS + stdio 2 case；取消项 SKIP（无令牌） |
| `driver::buffex` | `demo_buffex` | `SliceBuffRead/Write` 内存设备（无 runtime） | **已跑通** | UDS 收整条后 sans-io 驱动；取消自检 PASS |
| `driver::tokio` | `demo_tokio` | tokio UDS 读/写半部（按值传入） | **已跑通** | 4 case × Rust/Go × UDS；取消自检 PASS（预先 + 运行中） |
| `driver::compio` | `demo_compio` | compio UDS（按值传入，runtime 内） | **已跑通** | 4 case × Rust/Go × UDS；`--self-check` PASS；取消自检 PASS |

- `run-all.sh` 在 `--no-compio` 或 compio `--self-check` 失败时显式打印
  `SKIP driver=compio ...（验收第 3 条 compio 项不通过）`，不静默降级；
- 取消路径（token + 异步取消）：buffex（预先取消）、tokio（预先 + 运行中）、
  compio（预先 + 运行中）三条 PASS；sync 驱动按 D0 设计无取消令牌，显式 SKIP
  （`--strict` 下也不转 FAIL）。
- 对端覆盖：Rust `serde_json`/`rmp-serde`、Go、C++、TS；每驱动 × 每 case 均与
  全部可用对端跑一遍（`--all-peers`），证据目录 `<case>/<driver>-uds-<peer>/`。

### 2.3 可选/计划 case（尚未实现，不得宣称支持）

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

## 3. 对端/语言覆盖

| 语言 | JSON | MP struct MapName | MP struct Array | MP enum H | 交互方式 |
| --- | --- | --- | --- | --- | --- |
| Rust `serde_json` | ✅ SEMANTIC | — | — | — | demo crate bin；UDS + stdio |
| Rust `rmp-serde` | — | ✅ BYTE-EQUAL | ✅ BYTE-EQUAL | ✅ BYTE-EQUAL | demo crate bin；UDS + stdio |
| Go `encoding/json` + `vmihailenco v5` | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC（手写分派） | `scripts/gen-peers.sh` 生成；UDS |
| C++ `nlohmann/json` + `msgpack-cxx` | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC（手写分派） | `gen-peers.sh` 生成；UDS |
| TS/Node 原生 `JSON` + `@msgpack/msgpack` | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC（手写分派） | `gen-peers.sh` 生成（复用 interop-lab node_modules）；UDS |
| Python `json` + `msgpack` | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC | ✅ SEMANTIC（手写分派） | **入库 `peers/python/`**；`build-peers.sh`；UDS |
| C# / Java（仅文件矩阵） | ✅ SEMANTIC | ✅ SEMANTIC | —（结果文件为 MapName） | — | interop-lab 文件矩阵（`--matrix interop-lab`） |

### 3.1 interop-lab 五语言文件矩阵（`--matrix interop-lab`）

证据：`<run-id>/interop/`（`matrix.log`、`results/` 拷贝、追加 `denco` 的
`verify.py` 副本、`fixtures` 符号链接）。最终结果：

| 方向 | 内容 | 结果 |
| --- | --- | --- |
| denco → 五语言（中立校验） | demo 写 `denco.json`（JSON Null）/ `denco.msgpack`（MapName Null），中立 `verify.py` 与 cpp/go/csharp/java/ts 一起校验 | **PASS verify all 6 languages**（6/6） |
| 五语言 → denco | `demo_interop --read-results` 解码五语言写出的 JSON/MP 并与 canonical 比较 | **pass=9 / skip=1**；skip = `denco<-go msgpack`（interop-lab Go 用 int64 tag 0xd3，denco u64 只接受无符号 tag，见 §4 #6；JSON 与其余 4 语言 MP 全 PASS） |

> 该矩阵依赖 `.tmp/interop-lab`（不在仓库内）与 python3-msgpack；目录/结果缺失时
> 显式 `SKIP matrix=interop-lab`（可选矩阵未跑），`--strict` 下转 FAIL。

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
| 6 | Go 定宽整数（**S6 新发现细化**） | MP `u64` 解码**只接受** fixint/uint8/16/32/64 无符号 tag；`int8/16/32/64` 与负 fixint 报 `InvalidTag` | vmihailenco 对 `int64` 字段默认写 `int64` tag（`0xd3`），对 `uint64` 写 `uint64`（`0xcf`） | **适配**：`uint64` 字段可语义互解；`int64` 字段反向不可解 | Go 对端整数一律 `uint64`；仍与 denco 最小编码字节不同 → 只承诺 SEMANTIC |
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

> **§4 #6 的跟踪**：Go `int64` tag 兼容缺口的方案讨论与定稿见
> [issue #2](https://github.com/ljsnogard/denco.rs/issues/2)（L1 标识位读宽松 / L2 负 tag /
> struct 数值字段策略）；本表只记录现状与 demo 的处理方式。

---

## 5. 证据与复现

```bash
cd /root/projects/me.noli/old-cantare/denco
denco_demo/scripts/run-all.sh                    # 完整构建 + Rust+Go
denco_demo/scripts/run-all.sh --no-build         # 复用现有二进制
denco_demo/scripts/run-all.sh --peers rust       # 只 Rust
denco_demo/scripts/run-all.sh --cases mp-array,mp-enum-h
```

证据目录：`denco/.tmp/demo-results/<run-id>/`；报告 `report.txt` 内逐条 PASS/FAIL/SKIP。
字节级证据：`<case>/uds-<peer>/byte-equal.txt`（request/response 字节数、前 64 B hex、
`cmp: equal`）。

已知证据轮次：

| run-id | 内容 | 结果 |
| --- | --- | --- |
| `20261206-021002-627050` | CP1：同步驱动 sync × Rust 对端 × 4 case × UDS + stdio | PASS=6 FAIL=0 SKIP=1 |
| `20261206-023910-674337` | **CP3 主证据**：`--all-peers --matrix interop-lab`（4 驱动 × 4 case × Rust/Go/C++/TS × UDS + stdio + 取消自检 + 五语言矩阵，完整构建） | PASS=71 FAIL=0 SKIP=1 |
| `20261206-023823-673482` | CP3 默认矩阵：`run-all.sh`（Rust+Go，四驱动 + stdio + 取消自检，完整构建） | PASS=38 FAIL=0 SKIP=1 |
| `20261206-024003-675804` | CP3 `--strict`（同全对端+矩阵，SKIP→FAIL 模式，完整构建） | PASS=71 FAIL=0 SKIP=1 |
| `20261206-022752-662070` | **CP2（主证据，D0 最终 API `04050d4`）**：四驱动 × Rust+Go × 4 case × UDS + sync stdio + 取消自检 + compio 自检（完整构建） | PASS=38 FAIL=0 SKIP=1 |
| `20261206-022533-651319` | CP2 早期轮（D0 C2 提交前状态，结论相同） | PASS=38 FAIL=0 SKIP=1 |
| `20261206-022526-650118` | CP2 复核（`--no-build`，结论相同） | PASS=38 FAIL=0 SKIP=1 |
| `20261206-022543-653412` | `--no-compio`：compio 相关项显式 SKIP | PASS=28 FAIL=0 SKIP=2 |
| `20261206-021610-634292` | S6：sync × Rust+Go × 4 case × UDS + Rust stdio | PASS=10 FAIL=0 SKIP=1 |

---

## 6. 更新记录

- 2026-12-06（S6）：新增 Go 对端（`scripts/gen-peers.sh`），`run-all.sh` 默认
  `--peers rust,go`（并新增 `--no-build`）；补本矩阵与 PEER_PROTOCOL/README 骨架；
  发现并记录 Go `int64` tag 与 denco `u64` 解码的兼容边界（§4 #6）。
- 2026-12-06（CP2）：接入 buffex/tokio/compio 三驱动 bin 与取消自检，
  `run-all.sh` 增加 `--drivers` 维度与 compio `--self-check` 可用性探测；
  §2.2 四驱动全部跑通（handoff §2.D 验收第 3 条满足），主证据
  `20261206-022533-651319`（PASS=38 FAIL=0 SKIP=1）。
- 2026-12-06（CP3）：新增 C++（nlohmann/json + msgpack-cxx）与 TS/Node
  （@msgpack/msgpack）对端（`gen-peers.sh` heredoc 生成，工具链缺失 SKIP，
  `--strict` 转 FAIL）；新增 `demo_interop` 与 `scripts/prepare-interop.py` 的
  interop-lab 五语言文件矩阵（verify 6/6、反向 9/10 + 1 documented skip）；
  `run-all.sh` 支持 `--all-peers`（PASS=71）与 `--matrix interop-lab`；
  文档最终收口（README §11 验收五条自查、§12 D0 最终 API/feature 表）。
- 未完成/不做：默认矩阵不依赖可选工具链；`interop-lab` 反向 Go msgpack 的 1 条
  skip 属已记录的核心兼容边界（§4 #6），不删除检查。
