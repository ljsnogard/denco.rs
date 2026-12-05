# MP enum 跨语言 typed 消费：五语言实测与永久 fixture（B5）

> **一句话结论（2026-12-05）**：MP enum 的两条「零配置 / 手写分派即可消费」形状
> 已在 C++ / Go / C# / Java / TS **五语言全部实测通过**——H（`external_name()`：
> unit 为裸 variant 名、payload 为单 entry map）与 NameArray（`["Variant", payload]`）
> 都能被对端手写分派逐字段解出，且五语言**重新编码的字节与 denco 自身编码逐字节
> 一致**；对端按各自习惯产出的 array2 标识（整数或字符串）都能被
> `MpEnumRepr::auto()` 解出。`wrap = Bare` 只做「按 schema 两段读」演示（五语言
> 均跑通），**它不是单个自定界 MP 值，不作为通用互操作承诺**。永久回归以 7 个
> 小 fixture（合计 312 B，其他语言实际产出的 wire）+ 1 个 Rust 测试固化；
> 未改任何 denco 源码、未改公开 API、未提交实验工程与构建产物。
>
> 依据：`denco/.tmp/enum-quality-plan/PLAN.md` §B5；临时实验工程
> `denco/.tmp/interop-lab/`（`denco-probe/` + 五语言 enum 模式 + `verify.py enum`）；
> 运行记录 `interop-lab/results/run-all-enum.log`。

---

## 1. 背景与目标

`2026-12-05-mp-enum-orthogonal.md` 落地了 `MpEnumRepr` 三维配置与 `Auto` 解码，
但当时跨语言证据只有 **rmp-serde H 的逐字节双向**（Rust 生态内）。§B5 要回答的
是「其它语言的**手写分派**能不能稳定消费这些 wire，以及哪些组合是零配置/
需要适配/不可行」，从而把「denco 的 MP enum wire 可跨语言」从推定变成可复查的
证据，并沉淀为永久回归。

非目标（本任务未做）：JSON enum（属 B6，本轮决定不做）；修改 denco 源码或
`MpEnumRepr`；把五语言工程/构建产物入库；为 Bare 设计通用流式 API。

## 2. 实验设计

### 2.1 模型与四种 variant 形态

与 `mp_denco/tests/enum_orthogonal_.rs` 的 `FourShapes` 对齐（显式
`#[denco(tag = 0..3)]`，便于对端整数索引分派）：

```rust
enum Kind {
    #[denco(tag = 0)] Unit,
    #[denco(tag = 1)] Num(u64),
    #[denco(tag = 2)] Pair(u64, bool),
    #[denco(tag = 3)] Named { id: u64, tags: Vec<u64> },
}
struct Batch { id: u64, kinds: Vec<Kind> }   // 外层 MpStructLayout::MapName
```

固定样例：`id=42, kinds=[Unit, Num(7), Pair(1,true), Named{id:7,tags:[1,2]}]`。
外层用 MapName（字段名 `id`/`kinds`）而不用 Array，是为了让对端按**字段名**取值，
最贴近真实互操作；`kinds: Vec<enum>` 同时覆盖「struct 字段 + 容器元素位 enum
探测」这条父机转发路径。

### 2.2 五种 wire 与验证方向

| 组 | denco 配置 | 方向 | 目的 |
| --- | --- | --- | --- |
| `h/batch.msgpack` | `{Map1, Name, Bare}` + MapName | denco→对端、对端→denco | H 的 typed 消费 + 对端能否**重现** denco 字节 |
| `name_array/batch.msgpack` | `{Array2, Name, Null}` + MapName | 同上 | NameArray 的 typed 消费 + 字节重现 |
| `bare/{unit,num,pair,named}` | `{Bare, IndexMin, Bare}`，顶层 enum | denco→对端 | 「标识 + payload」两段读演示（五语言均跑通） |
| `results/enum/<lang>_auto.msgpack` | 对端产出 → denco `MpEnumRepr::auto()` | 对端→denco | 对端整数/字符串标识 array2 的自动识别 |
| `results/enum/<lang>_bare.json` | 对端两段读结果 | 对端→中立 | 用 JSON 记录 Bare 语义，供中立校验 |

五语言分派均为**手写**（复用各工程已有 MP helper：C++ `msgpack::object`、
Go `RawMessage`、C# `MessagePackReader`/tree、Java `Value`/`MessagePacker`、TS
`decode`）：H 的 unit 分支认裸字符串、payload 分支认单 entry map；NameArray
认 2 元素数组；Bare 用各语言「连续读两个值」的能力（C++ `msgpack::unpack(offset)`、
Go `msgpack.NewDecoder`、C# `MessagePackReader` 顺序读、Java `MessageUnpacker`
顺序读、TS `decodeMulti`）。对端重新编码 H / NameArray 时使用**手写 packer**
并开启最小编码（Go `UseCompactInts(true)`），以便做字节级比较。

### 2.3 校验层次（三层，互相独立）

1. **denco 侧自检**（`denco-probe gen`）：编码后用对应配置整块 + 1 字节窗口
   解码回原值；
2. **对端自证**（各语言 enum 模式）：解出 H / NameArray 后按固定值逐字段断言，
   并把重新编码的字节与 denco fixture 逐字节比较；
3. **denco 侧复核 + 中立校验**（`denco-probe check`、`verify.py enum`）：
   - denco 用对应 `MpEnumRepr` 解码五语言回写的 H / NameArray / auto 文件并
     逐字段断言；H / NameArray 再做「peer 字节 == denco 参考字节」的比较；
   - 中立的 `python3-msgpack` 独立解析 denco fixture 与五语言回写（含
     `expected.json` 中立期望表），不依赖 denco 或任何语言的解码器。

## 3. 实测结果矩阵（2026-12-05，本机）

命令：`cd denco/.tmp/interop-lab && ./run-all.sh enum`（五语言 + 三层校验全绿）；
原有 `./run-all.sh`（JSON / MP struct 布局）在同一实验工程上仍全绿。

| 语言 | 库（版本） | H typed 消费 | NameArray typed 消费 | H 重编码 == denco 字节 | NameArray 重编码 == denco 字节 | Bare 两段读 | 产出的 auto 标识 | denco `auto()` 解码 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| C++ | msgpack-cxx 7.0 | PASS | PASS | PASS | PASS | PASS | 整数索引 | PASS |
| Go | vmihailenco/msgpack v5.4.1 | PASS | PASS | PASS | PASS | PASS | 整数索引 | PASS |
| C# | MessagePack-CSharp 3.1.12 | PASS | PASS | PASS | PASS | PASS | **字符串名** | PASS |
| Java | msgpack-core 0.9.12 | PASS | PASS | PASS | PASS | PASS | 整数索引 | PASS |
| TS | @msgpack/msgpack 3.1.3 | PASS | PASS | PASS | PASS | PASS | 整数索引 | PASS |

补充事实：

- H / NameArray 的「重新编码 == denco 字节」是五语言**各自独立**达成的
  （因此永久 fixture 只提交一份代表，见 §4）；
- `auto` 输入覆盖了整数与字符串两条标识路径：C# 用字符串标识（其 wire 恰好与
  NameArray 相同），C++/Go/Java/TS 用整数标识（四者 wire 相同）；
- 五语言对「unit 的 array2 包裹 + nil payload」「payload 的 struct/tuple 嵌套
  数组或 map」都能按 schema 分派，未出现需要库级 enum 支持的情况。

## 4. 永久 fixture（入库）

位置：`mp_denco/tests/fixtures/enum/`；测试：
`mp_denco/tests/enum_cross_language_fixtures_.rs`。

| 文件 | 来源语言 | 字节数 | 用途 |
| --- | --- | ---: | --- |
| `h/batch.msgpack` | C++ | 52 | `external_name()` 解码 + denco 编码逐字节断言 |
| `name_array/batch.msgpack` | Go | 54 | `name_array()` 解码 + denco 编码逐字节断言 |
| `auto/cpp.msgpack` | C++ | 38 | `auto()` 解整数标识 |
| `auto/go.msgpack` | Go | 38 | 同上 |
| `auto/csharp.msgpack` | C# | 54 | `auto()` 解字符串标识 |
| `auto/java.msgpack` | Java | 38 | 同整数标识 |
| `auto/ts.msgpack` | TypeScript | 38 | 同整数标识 |

**为什么 H 只提交 C++、NameArray 只提交 Go**：五语言独立重编码的字节完全一致，
提交哪一份都等价；选不同语言各一份可以顺便记录「跨语言可重现」这一事实，同时
把文件总量压在 7 个、312 B（全部为小文件，秒级生成/校验）。详细来源、hex、
sha256 与复制命令见该目录 `README.md`。

**为什么不提交 Bare fixture**：`wrap = Bare` 的 payload variant 在 wire 上是
「标识值 + payload 值」两个 MP 值（unit variant 才只有一个裸标识），不是单个
自定界值；把它放进父 struct 会与 `SkipValue`（`UnknownPolicy::Skip` /
`DuplicatePolicy::{First,Last}`）冲突（见 `2026-12-05-enum-quality-and-tooling.md`
§B3）。因此 Bare 只在实验工程里做「按 schema 两段读」演示，不作为入库回归或
通用承诺。

**为什么无新源码改动**：本任务只用公开的 `MpEnumRepr` / `MpFormatConfig` 与
derive 生成的编解码入口，验证的是既有能力；不需要（也不应该）改
`mp_denco/src` 或 `denco_macro`。

## 5. 复现命令

```bash
cd /root/projects/me.noli/old-cantare/denco/.tmp/interop-lab
./run-all.sh enum          # 生成 fixture → 五语言 enum → denco 复核 → 中立校验
# 重新复制永久 fixture 的命令见 mp_denco/tests/fixtures/enum/README.md

cd /root/projects/me.noli/old-cantare/denco
CARGO_TARGET_DIR=.tmp/target-crosslang \
  cargo test -p mp_denco --offline --test enum_cross_language_fixtures_
```

`run-all.sh enum` 的关键 PASS 行（节选 `results/run-all-enum.log`）：

```text
PASS gen enum fixtures（H / NameArray / Bare 三组，denco 往返与 1 字节窗口自检通过）
OK cpp/go/csharp/java/ts enum h=4 name_array=4 bare=4 auto=1 h_bytes=ok name_array_bytes=ok
PASS denco-check cpp/go/csharp/java/ts h=4 name_array=4 auto=4 h_bytes=ok name_array_bytes=ok
PASS verify enum cpp/go/csharp/java/ts
PASS verify enum all 5 languages
```

## 6. 边界与未验证项（诚实标注）

1. **Bare 非自定界**：两段读成立的前提是「先按 schema 知道标识，再按标识读
   payload」，且不能嵌入可能被跳读的父 struct。本实验的 Bare 是顶层 enum；
   没有验证「Bare enum 作为 struct 字段 + Skip」以外的更多父机组合（结论仍是
   不应使用）。
2. **对端是手写分派**：五语言工程不依赖任何库的 enum 默认形状；本结果证明
   「按 denco 的 wire 手写分派可行」，**不**证明各库默认 struct/enum 编码能
  零配置产出 H/NameArray（各库默认并不相同，见
   `2026-12-05-cross-language-json-msgpack-interop.md`）。
3. **字节一致的适用范围**：只对「Batch MapName + 四种形态 + 小整数/短字符串」
   验证；大整数（>127，走 uint8/16/32）、长字符串（str8+）、map 字段顺序、
   `Option` 缺省、浮点等未在本组 fixture 中覆盖；对端 packer 也特意开了最小编码，
   未验证「库默认非最小编码」的场景（字节会不同，但语义解码仍应可行）。
4. **工具链固定**：C# 固定 MessagePack-CSharp **3.1.12**（4.x 是破坏性 API，
   工程基线如此）；Java msgpack-core 0.9.12；TS @msgpack/msgpack 3.1.3；
   msgpack-cxx 7.0；Go vmihailenco v5.4.1。换版本需重跑 `./run-all.sh enum`。
5. **JSON enum 不在本任务**：JSON 侧仍恒为 `["V", payload]`（B6 本轮不做）。
6. **环境依赖**：五语言工具链与工程在 `denco/.tmp/interop-lab/`（临时目录），
   永久 fixture 是静态字节，Rust 回归不依赖这些工具链；但重新生成需要它们。
7. **验证时的并行写域**：本任务实施期间并行任务（P3-5 系列）正在改
   `denco_macro/src/*`，`cargo test` 曾因其中间态编译失败；Rust 回归的最终
   验证以工作区当时的 `denco_macro` 为准（若失败先确认非本任务 fixture/测试
   问题），详见 `.tmp/commit-b5.txt` 的记录。
