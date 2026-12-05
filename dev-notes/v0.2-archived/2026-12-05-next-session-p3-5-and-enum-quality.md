# 下一会话提示词：P3-5 借用收尾、enum 正交化后续与质量收口

> **当前结论**：2026-12-05 会话已完成：① 修复 3 个已知缺陷（JSON `\uXXXX`/短转义
> 解码、JSON 流式末尾转义、MP `array_default` 的 `OptionRepr`）；② MessagePack
> 无 Tag variant 表示（先 opt-in `MpVariantRepr`，后按用户拍板升级为 **enum 表示
> 正交化**：union 级原语 + 三维配置 `MpEnumRepr` + 运行时识别，覆盖全部候选表示，
> rmp-serde H 零配置双向逐字节一致）；③ 修复新发现的「父 struct 内嵌 enum 容器
> payload」解码缺陷；④ P3-0～P3-4（allocator provider、公开 `denco_decoder_in`、
> arena 借用输出）。下一会话：**P3-5 借用收尾、enum 正交化后续增强、质量收口
> （trybuild/基准）**。本文件是交接提示词，不是设计文档。

## 0. 仓库与基线

- 仓库：`/root/projects/me.noli/old-cantare/denco`
- 分支：`feat/packer-reformer`；基线 HEAD：见 §5 提交列表最新一条
  （本会话末 HEAD；以 `git log` 为准）
- 工作区应干净；`cargo test --workspace --offline` 全绿（**28 个 test target /
  310 passed**）。`denco_macro`/`mp_denco` 测试需要 nightly `allocator_api`；
  bumpalo 仅 `denco_macro` dev-dependency。
- 本文件 §2.D 新增**最终目标**：跨语言兼容 example / demo crate（最低优先级，
  必须等其他任务完成后才可开始，详见 §2.D）。
- 条件互操作测试（默认不跑）：
  `cargo test -p json_denco --features serde-interop --test serde_interop_ --offline`
  （13 通过）、`cargo test -p mp_denco --features serde-interop --offline`
  （全绿，含 enum 正交化 12 用例与 rmp H 零配置互操作）。

## 1. 本轮已落地状态

### A. 三个已知缺陷（已修复）

- `96e4e70`：JSON 解码支持 `\r \b \f \/ \uXXXX`（含代理对，流式安全），编码侧补
  `\r\b\f` 短转义；System.Text.Json 默认输出可解；未新增公开错误变体。
- `e03ac00`：JSON 流式编码进入 `Close` 前冲刷 pending 转义；1 字节窗口回归。
- `cd2e66f`：`MpFormatConfig::array_default()` 的 `OptionRepr` 改为 `Null`。

### B. MP enum 表示：从 opt-in 两态升级为正交化（已完成）

- 先落地 opt-in `MpVariantRepr::{Tagged,NameArray,IndexMin}`（`d0e3cb2`），
  默认 wire 不变；
- 用户提出「把候选表示归纳为正交维度 + 运行时识别」后，spike 验证通过
  （`.tmp/enum-orthogonal/REPORT.md`，临时产物），用户拍板正式落地：
  - 设计：[`2026-12-05-mp-enum-orthogonal.md`](../2026-12-05-mp-enum-orthogonal.md)
    （`e2cdea3`，含结论、三维模型、Auto 规则、支持矩阵、breaking 面、阶段计划）；
  - 阶段 1（`d9d46f1`）：`abs_denco` union 级原语（`EnumWrap`、`TokenEvent::
    EnumBegin/EnumEnd`、`DecodeAction::{NeedEnumHead,NeedEnumHeadOrNull,
    NeedEnumEnd}`、`EncodeAction::{WriteEnumHead,WriteEnumEnd}`、
    `ElemKind::Enum`、`DecodeAction::{elem_kind,or_null}`）+ derive enum 生成物
    重构 + JSON/MP 适配；默认 JSON/MP wire 逐字节不变，既有测试零回归；
  - 阶段 2（`4593c2e`）：`MpEnumRepr` 三维配置（`wrap=Array2/Map1/Bare/Auto` ×
    `identity=Tagged/Name/IndexMin/Auto` × `unit=Null/EmptyArray/EmptyMap/Bare`），
    单一 `MpFormatConfig.enum_repr` 字段（取代临时的 `variant` 字段），
    `MpVariantRepr`/`with_variant_repr`/`array_compat()`/`map_name_compat()`
    保留为兼容 preset；`Auto` 仅解码（编码报
    `MpEncodeKind::UnsupportedEnumAuto`）；
  - 实测：24 组合精确 wire + 往返 + 1 字节窗口、Auto 解全部候选、被 pin 排除报
    `InvalidTag`、嵌套/1 字节/同步异步；**rmp-serde H 零配置双向逐字节一致**
    （`{Map1,Name,Bare}` + Array 布局 == `to_vec`、+ MapName == `to_vec_named`，
    unit/newtype/tuple/struct 四形态）。
- 同批修正：旧文档「rmp payload 总被数组包裹」的说法（实际不包数组，故 H 可逐
  字节一致），`2026-12-05-mp-no-tag-compat.md` 已回填。

### C. 新发现缺陷 D（已修复）

- `8dda0ed`：父 struct/容器内嵌 enum 的 tuple/容器 payload 解码在末尾报
  `UnexpectedToken`。根因：tuple variant 最后一个元素后直接进 `UnionEnd`，把
  payload 自己的 `SeqEnd` 误当 union 结束。修复：`TupleEnd` 状态先消费 payload
  `SeqEnd`。回归 `denco_macro/tests/nested_enum_payload_.rs`。

### D. P3（arena/借用与 allocator 上下文，P3-0～P3-4 已落地）

- `a07da32` P3-0：`abs_denco::message::__alloc` provider + `copy_*_in` 安全 arena
  拷贝 helper（`Vec→Box<[T]>→Box::leak`，无 unsafe）。
- `6ce5b1f` P3-1：生成物去 `A::default()`（10 显式 + 15 隐含），旧入口签名/约束
  不变；隐藏入口 `__denco_decoder_in_`。
- `a823430` P3-2：公开 `denco_decoder_in(alloc, config)`（仅「恰 1 个 allocator
  类型参数」；`A: Allocator + Clone`，不要求 Default）；arena-owned 容器。
- `9cd7dc7` P3-3/P3-4：`&'a str` / `&'a [u8]` / `&'a [T]` / `&'a mut [T]`
  （含 `Option`）encode+decode；命名生命周期 + 恰 1 个 allocator 参数 + `A: 'l`；
  `#[denco(skip)] PhantomData<A>` witness。
- 文档回填：`2026-12-01-v0.2-sans-io-and-allocator.md` §8.6、
  `2026-12-05-p2-containers-and-allocator.md` §4.5。
- 明确仍不做：`Output = &'a mut T` placement（需 unsafe，实施前确认）、sink 路径、
  零拷贝输入借用、`&'a [Inner]`、enum/容器元素位置的借用解码、内层容器显式
  allocator。

## 2. 下一会话任务

**优先级与顺序（硬约束）**：`A` 最高 → `B` → `C` → **`D` 是最终目标，最低优先级**。
最终目标内再分两步：**`D0`（abs_denco 以 feature 提供驱动层现成 API）→ `D`（跨语言
demo）**。`D0` 与 `D` 都必须等 `A`/`B`/`C` 全部完成（或经用户明确决定不再做）之后
才能开始（`D0` 是 demo 的前置能力，demo 不得再自行复制驱动 loop）；
**禁止为了冲目标提前做 `D`**，也不得为 `D` 提前改动核心 crate 的依赖/API。

### A. P3-5（借用输出收尾，优先级最高，接 P3-3/4）

- `&'a [Inner]`（用户类型元素）借用切片解码：复用 `Vec<Inner, A>` 子机 + SeqEnd 后
  `into_boxed_slice()→Box::leak`；注意 `#[denco(default)]` 与 `Option<&'a [Inner]>`。
- 把借用类型支持从「仅顶层 struct 字段」放开到：容器元素位置、数组元素、
  `Box/Rc/Arc` 包装内部、enum payload；同步 schema 门禁与 encode/decode 生成物，
  注意内层 allocator 传递。
- 内层容器显式 allocator（`Vec<Vec<T, A>>`）——P2 §3.2 残留；需决定内层 A 是否
  与外层同一 arena handle。
- （可选，需用户确认）`Output = &'a mut T` 原地构造：unsafe placement slot +
  drop guard，属独立优化阶段；sink/零拷贝输入借用留后续。

### B. enum 正交化后续（能力已齐，以下为增强/收口）

- **Auto 宽容策略文档化**：wrapped unit 同时接受 `nil`/`[]`/`{}`（unit 维度不做
  严格 pin）；若需要严格校验，考虑新增按 unit 形状 pin 的解码配置。
- **unit 维度的边界**：`unit=Bare` 只对 `VariantShape::Unit` 生效；newtype payload
  为 `()` 的 variant 仍视为带 payload，文档已写，测试可补。
- **`Bare` 包裹的 SkipValue**：`UnknownPolicy::Skip` 本就未实现；若实现 Skip，需
  处理非自定界 enum（建议：Bare payload variant 仅在显式配置下使用，Skip 拒绝）。
- **可选 API 收敛**：是否把 `WriteVariantTag` 合并进 `WriteEnumHead`（少一个动作）；
  是否提供 `Auto` 的常用「部分 pin」preset（如 wrap 固定、identity Auto）；
  是否为 H 提供整体 preset（如 `MpFormatConfig::rmp_default()`）——均需按 AGENTS #1
  确认后再动公开 API。
- **跨语言 typed 消费补测**：C++/Go/C#/TS 对 `Map1`/`Bare`/H 的默认消费（本轮只
  实测 rmp-serde，其余沿用 B2 语义结论）；可复用 `.tmp/interop-lab`。
- **JSON enum 表示配置**：建议不做（保持 JSON `["V", payload]` 约定，避免与
  `NameArray` 同构性丢失）；若要做需先拍板。

### C. 质量与收口

- **compile-fail 测试**：借用类型边界、enum `Auto` 编码报错、0/≥2 allocator 参数
  等目前靠手工探针，建议引入 trybuild 写 ui 测试。
- **基准**：1 字节窗口大对象、enum Auto 探测开销、`--no-run` 编译时间对比。
- P2 残余：三层及以上嵌套容器、`HashMap`/`HashSet` no_std 等价物、enum payload
  的数组/借用/owned 切片与 payload 位置 `Option<容器>`。
- 收口检查命令：

```bash
cd /root/projects/me.noli/old-cantare/denco
timeout 500 cargo test --workspace --offline          # 28 targets / 310 passed
timeout 300 cargo clippy --workspace --all-targets --offline
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --offline
timeout 200 cargo test -p json_denco --features serde-interop --test serde_interop_ --offline
timeout 300 cargo test -p mp_denco --features serde-interop --offline
rustfmt --check --edition 2024 <改动文件>
cd .. && python3 format_use_imports.py --check denco
```

### D. 最终目标（最低优先级，最后做）：跨语言 JSON / MessagePack 兼容 example / demo crate

> 这是本阶段**最终验收型目标**：把 denco v0.2 的「完全体」用一个可运行的 demo 展示
> 出来，证明它确实能与各语言主流 JSON/MessagePack 序列化框架按配置互操作。
> **排序硬约束**：必须等 `A`/`B`/`C` 完成后再开始；未完成前不得提前实施。
>
> **2026-12-06 用户修订（重要）**：最终目标前必须先做 **D0：abs_denco 通过
> feature 的方式提供驱动层现成 API**（stdio / tokio / compio / abs_buff-buffex）。
> 此前 demo 调研方案假设 denco 不导出驱动 loop、需要 demo 自行复制约 170 行驱动，
> 该假设被用户否定：驱动层应作为**用户可依赖的现成能力**由 `abs_denco` 提供，demo
> 只负责调用。D0 的公开 API 与 feature 形状须先设计并在 dev-notes 记录因果
> （AGENTS #1 的「公开 API 须确认」在本目标上由用户 2026-12-06 的指令授权，但设计
> 仍需自评优劣并记录）。相应修订：为 D0 允许给 `abs_denco` 增加**默认关闭**的
> 可选依赖与 feature，默认构建的 no_std/依赖边界不变。

**目标**：新增一个 example 或一组 example / 一个 demo crate（建议 workspace member
`denco_demo/`，`publish = false`；或 `examples/interop-demo/`），展示「如何用 denco
v0.2 配置」与各语言 JSON/MP 框架互操作。demo 必须使用 **denco v0.2 完全体**：

- sans-io 核心 + derive 用户入口（`denco_encoder` / `denco_decoder` /
  `denco_decoder_in`）+ format wrapper（`JsonEncoder`/`JsonDecoder`、
  `MpEncoder`/`MpDecoder`）；
- **驱动部分（2026-12-06 修订）**：必须使用 **D0 在 `abs_denco` 中提供的
  feature-gated 驱动层现成 API**，至少覆盖并实际跑通四种驱动形态——同步
  `std::io`（stdio）、`tokio` 异步、`compio` 异步、`abs_buff`（buffex sans-io）；
  demo **不得**自行复制驱动 loop（此前调研方案中的自写驱动/适配层假设作废）；
- **调用者简单入口**：demo 的 `main`/示例函数应像真实用户那样用入口 + 驱动，
  不得为了 demo 手写协议机或绕过 token 层；
- 传输：使用 **Unix domain socket**（同步阻塞与异步各至少一条路径）与对端进程通信；
  也可保留 stdin/stdout 管道作为对照。

**对端与配置展示**（复用 `.tmp/interop-lab` 五语言工具链 + canonical fixtures；
配置映射见 `2026-12-05-cross-language-json-msgpack-interop.md`）：

- JSON 对端：Rust `serde_json`、C++ `nlohmann/json`、Go `encoding/json`、
  C# `System.Text.Json`/`Newtonsoft.Json`、Java Jackson、TS `JSON.stringify`；
  denco 配置：`JsonFormatConfig` + `MessageConfig{order,unknown,duplicate,
  option_repr: Null}`；
- MP struct 对端：`rmp-serde`（`to_vec`/`to_vec_named`）、`msgpack-cxx`
  （`MSGPACK_DEFINE`/`_MAP`）、Go vmihailenco、C# MessagePack-CSharp、Java
  msgpack-core、TS `@msgpack/msgpack`；denco 配置：`MpStructLayout::{Array,
  MapName}` + `OptionRepr::Null`；
- MP enum 对端：`MpEnumRepr::external_name()`（rmp-serde H 零配置）、
  `MpEnumRepr::name_array()` / `auto()`（混合读）等；`IndexMin` 需
  `#[denco(tag = N)]`；
- 明确展示边界：JSON bytes 数字数组 vs base64、128 位整数、Date/ext、NaN、
  `MapTag` 私有布局——这些要在 demo 文档里标注「需适配层/避开」。

**建议形态**：

1. `denco_demo` crate：`producer`（denco 编码 → UDS）/`consumer`（对端语言解码）、
   以及反向（对端编码 → denco 解码）；每语言一个最小 peer（可复用 interop-lab
   工程或写轻量脚本）；
2. 一键脚本 `run-all.sh`（或 cargo alias）编排：启动对端 UDS server/client +
   demo；至少 JSON 与 MP 各覆盖 2 个语言（含 rmp-serde 零配置 H + 一个手写分派
   对端），其余语言以脚本/配置矩阵形式提供（可选跑）；
3. `README.md`：每语言/格式的 denco 配置映射表、驱动选择说明、如何新增对端。

**验收标准**：

- `cargo build/test` 在 workspace 内通过（demo 不破坏核心 crate 的 no_std/依赖边界；
  tokio/compio/buffex 仅作为 demo 的 dev-dependencies 或 demo crate 依赖）；
- `run-all.sh` 可一键跑通；每种演示给出「denco → 对端」「对端 → denco」双向语义
  互解证据；能逐字节一致的组合给出字节级证据；
- 四种驱动（stdio/tokio/compio/abs_buff）至少各有 1 条实际跑通路径；
- 至少覆盖 JSON + MP struct + MP enum（H）三类；Unix domain socket 通信实测可跑；
- 文档说明每语言配置与不兼容项，不夸大兼容范围。

**交付物**：demo crate（或 examples 目录）+ `run-all.sh` + `README.md` + 配置矩阵；
可参考 `.tmp/interop-lab`（临时目录，不入库）与
`2026-12-05-cross-language-json-msgpack-interop.md` 的映射表。

**禁止**：在 `A`/`B`/`C` 完成前开始；为 demo 给核心 crate 增加非必要依赖；
手写绕过驱动/入口的「假 demo」；把 demo 产物（对端语言工程/构建产物）提交入库
（建议只提交脚本、配置与说明，peer 工程生成或引用临时目录）。**修订（2026-12-06）**：
D0 允许为 `abs_denco` 增加默认关闭的 feature 与可选依赖（stdio/tokio/compio/
buffex 驱动），默认构建边界不变；demo 自身只依赖「在 demo crate 中显式启用这些
feature 后的 abs_denco」。

## 3. 注意事项

- **MP enum 配置已换代**：用 `MpFormatConfig.enum_repr: MpEnumRepr`（三维），旧的
  `MpVariantRepr`/`with_variant_repr`/`array_compat()`/`map_name_compat()` 是兼容
  preset；`Auto` 只能用于解码（编码报 `MpEncodeKind::UnsupportedEnumAuto`）。
- 默认 wire 不变：JSON enum `["V", null]`；MP 默认 `Tagged` `92 cd <u16> ...`；
  `array_default()` 的 `OptionRepr` 已是 `Null`（不要再作为必需步骤）。
- `abs_denco` 封闭公共枚举本轮新增 10 个变体 + `EnumWrap`（breaking，用户已确认
  0.x 接受）；外部手写产品机需补 `match`。
- 环境：`.tmp` 下临时产物（interop-lab、mp-compat-research、enum-orthogonal、
  p3-plan）均被 `.gitignore` 忽略；跨语言环境
  `cd .tmp/interop-lab && ./run-all.sh`（Go/Dotnet cache 需重定向到工作区）。
- 旧交接提示词已归档于 `dev-notes/v0.2-archived/`（本文件在会话开始后也应移入）。

## 4. 关键文档索引

- enum 正交化（本次核心设计）：`2026-12-05-mp-enum-orthogonal.md`
- MP 无 Tag 早期设计与拍板（部分结论已被上者取代）：`2026-12-05-mp-no-tag-compat.md`
- 跨语言 JSON/MP 默认行为与配置映射：`2026-12-05-cross-language-json-msgpack-interop.md`
- P3 allocator/借用契约与落地回填：`2026-12-01-v0.2-sans-io-and-allocator.md` §8
- P2 容器/allocator 与 P3 入口拍板：`2026-12-05-p2-containers-and-allocator.md` §4
- serde 条件互操作矩阵：`2026-12-05-serde-interop-conditional-tests.md`
- 复合层 API：`2026-12-05-message-layer-public-api.md`
- derive 用户入口：`2026-12-05-derive-user-entry.md`

## 5. 本会话提交（新→旧，`87c7849..` 本文件提交前）

- `4593c2e` F2：enum 正交化阶段 2（MpEnumRepr 三维配置 + Map1/Bare/Auto + rmp H）
- `d9d46f1` F1：enum 正交化阶段 1（union 级原语 + derive/JSON/MP 适配）
- `13c931b` 文档：B 设计回填 enum 正交化拍板
- `e2cdea3` 文档：MP enum 表示正交化设计（用户拍板 A）
- `8b6200f` 文档：下一会话交接提示词（P3-5 + MP NameMap + 质量收口）
- `568fd5d` 文档：回填 P3 落地状态
- `9cd7dc7` P3-3/P3-4：arena 借用输出
- `a823430` P3-2：公开 `denco_decoder_in`
- `8dda0ed` 修复：父 struct 内嵌 enum 容器 payload 解码收尾
- `6ce5b1f` P3-1：生成物去 `A::default()`
- `a07da32` P3-0：provider + arena helper
- `ced802f` / `fa43642` / `18c13bb` / `d0e3cb2` / `771a159` / `d07baac`：
  B 阶段实现与文档（opt-in `MpVariantRepr`、六语言实测、设计拍板）
- `8c4fe9c` / `cd2e66f` / `e03ac00` / `96e4e70`：A 三缺陷修复与文档回填
