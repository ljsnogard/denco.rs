# enum 质量收口与工具链：B1–B6 / C1–C4 决策记录

> **当前结论（2026-12-05 质量收口轮）**：enum 正交化后的后续增强与质量收口已逐项
> 决定——**B1/B4/B6 不做任何公开 API 变更**；**B2/B3 只做文档更正 + 回归测试**；
> **B5（五语言 typed 消费补测）后续单独安排**；**C1 采纳 trybuild compile-fail**、
> **C2 采纳自写 `std::time` harness（不引 criterion）**（C1/C2 由 quality-infra
> 任务实施，落地后回填实测数字）；**C3 本轮只做 enum payload 的固定数组/owned
> 切片，三层嵌套与 HashMap no_std 不做**；**C4 收口命令清单已逐条实测可用**。
> 详细研究/可行性/工作量在 `denco/.tmp/enum-quality-plan/PLAN.md`（临时产物，
> 不入库）；本文件记录**为什么**这么决定。

---

## 1. 背景

- 前置：`2026-12-05-mp-enum-orthogonal.md` 的阶段 1/2 已落地（`MpEnumRepr` 三维
  正交 + `Map1`/`Bare`/`Auto` + rmp H 零配置互操作），交接
  `2026-12-05-next-session-p3-5-and-enum-quality.md` §2.B/§2.C 列出后续项。
- 本轮目标：在**不改变公开 API**的前提下把 B 项收口为「文档 + 测试」，并确认
  C 项质量基建与残余项的取舍。
- 方法：只读核对源码 + 在 `.tmp/` 建独立 probe 实测（trybuild/criterion 离线、
  B1/B2/B3 行为、五语言 interop-lab 基线、全量收口命令）；全程未改被跟踪文件。
- 并行会话：P3-5a（`&'a [Inner]` 借用切片解码，`81668c4` 已提交）与 P3-5b 正在
  改 `denco_macro/src`；本轮 B 项刻意不碰 `denco_macro/**`。
- **授权记录**：用户在本轮明确授权 agent 对「是否新增解码严格性配置」等公开 API
  问题自决，但要求把因果记录在 dev-notes（AGENTS#1 的补充约定）；本文件即该记录。
  所有决定均为「**不做**公开 API 变更」，因此没有需要事后追认的 breaking 面。

## 2. B 项逐项决策

### B1 Auto 宽容策略：文档化 + 测试固化，不新增 pin API

**事实**（实测 + 代码）：MP 解码产品机在 enum unit payload 位置只校验「空形状」——
接受 `nil`（`0xc0`）、空 array 头（`0x90`）、空 map 头（`0x80`），**与配置的
`unit` 轴取值无关**；非空数组/map 报 `Token(InvalidTag)`（
`mp_denco/src/message/decode_.rs` 的 `NeedValue{Unit}` 分支）。JSON 侧相反：
unit 只接受 `null`。

**候选**：① `MpEnumRepr` 加 `unit_decode: MpUnitDecode::{Any, Pinned}`（最小，
但破坏全部结构体字面量构造者与 preset）；② `MpFormatConfig` 加独立 decode
policy（更大）；③ 直接让 `unit` 轴兼作严格 pin（改变现有宽容读，破坏 H/跨语言
读取）；④ 只加只读 `validate()`（回答不了严格需求）。

**决策：不做**（选「文档 + 测试」）。理由：① 三种形状语义等价（都表示「无
payload」），宽松读不会误收非空 payload，严格校验只提供协议审计价值；② 真 pin
必须动 `MpEnumRepr` 公开字段（0.x 虽可 breaking，但每轮都需用户拍板），而当前无
跨语言实测案例表明需要它；③ 宽容是 rmp/其它语言 unit 约定差异的兼容路径。
**触发条件**：若出现「对端协议要求 unit 形状必须与 schema 完全一致」的实际案例，
再按候选 ① 设计并请用户确认。

**文档位置**：`MpUnitPayload` 的「解码宽容性」小节、`MpEnumRepr` 的两条解码
边界、`mp_denco/src/message/{mod.rs,decode_.rs}` 模块文档；本文件与
`2026-12-05-mp-enum-orthogonal.md` §3.5。**测试**：
`mp_denco/tests/enum_orthogonal_.rs::wrapped_unit_lenient_decode_`（三种 unit pin ×
三种 payload × 整块/1 字节窗口 + 非空拒绝 + 父机路径）；
`json_denco/tests/enum_unit_strict_.rs::json_enum_unit_strict_`（JSON 只认 `null`
的对称性）。

### B2 `unit = Bare` 边界：现状正确，补测试 + 修文档笔误

**事实**：`has_payload` 由 variant 形状决定（`denco_macro/src/encode_.rs`），
newtype payload 为 `()` 的 variant（`Variant(())`）仍是「带 payload」：在
`{Array2, Name, Bare}` 下写 `["Empty", nil]`、H 下写 `{"Empty": nil}`，不会退化为
裸标识。**新发现（实测）**：H 配置解码时，裸标识 `"Empty"` 会被**宽容**解成
`Empty(())`——因为 `unit = Bare` 允许裸标识头，且该 variant 的 payload 类型是
unit，token 层直接合成了 unit payload。这不是「newtype 退化为 unit variant」
（unit variant 是 `Unit`，名字不同），而是 `unit = Bare` 宽容读的延伸，已写入
测试注释固化。

**决策**：不新增配置；修正 `MpEnumRepr` rustdoc 里不存在的 `Variant::Empty(())`
写法为 `Variant(())`，并在测试里固化「编码不脱出包裹 + 非 Bare 配置拒绝裸标识
+ H 下宽容合成 unit payload」三件事。**测试**：
`mp_denco/tests/enum_orthogonal_.rs::unit_bare_newtype_unit_payload_`。

### B3 `Bare` + `UnknownPolicy::Skip`：更正「Skip 未实现」，文档约定互斥

**关键更正**：`Skip` **早已实现且有用例**——JSON / MP 产品机都有跨 feed
`SkipState`，derive 在 `unknown = Skip` 与 `duplicate = First/Last` 时发
`SkipValue`。仓库里多处「v1 未实现」注释是 v0.1 遗留，已在本轮清理
（`abs_denco/src/message/{config_.rs,primitives_.rs}`、本目录两份旧文档）。

**真实问题**：`SkipValue` 只跳「恰好一个完整 MP 值」；`wrap = Bare` 的 payload
variant 在 wire 上是「标识值 + payload 值」**两个** MP 值，因此父 struct 用
`Skip`（或 `First/Last`）跳过这类未知/重复字段值时会漏掉 payload 并错位。实测
错误是显式 `Token(InvalidTag)`（偏移落在 payload 首字节），**不会静默产错值**；
H（单 map 值）与裸 unit 标识（单值）两条对照均正常。`unit = Bare` 只写标识
一个值，**不受限**。

**决策**：不做编译期/运行期强制拒绝——`MpFormatConfig` 是运行期值，derive 无法
在编译期知道；`MpDecoder::new`/`MpEncoder::new` 是不会失败的构造器，改成
`Result` 属 breaking、panic 违反仓库纪律；`debug_assert` 只覆盖 debug。改为
**协议约定 + 测试固化**：在 `MpEnumWrap::Bare`、`MpEnumRepr`、`MpUnitPayload`、
模块文档与 `abs_denco` 的 `UnknownPolicy::Skip` 注释中写明互斥条件；测试
`mp_denco/tests/enum_orthogonal_.rs::bare_wrap_skip_desync_` 固化「Bare payload +
Skip 报错 + H/裸 unit 两条对照成功」。

### B4 可选 API 收敛：三项全部不做

1. **合并 `WriteVariantTag` → `WriteEnumHead`**：减少一次 parser↔generator 往返，
   但字节不变、估算收益 <3%；破坏面覆盖 `abs_denco` 封闭公共枚举（breaking）、
   derive 生成物、JSON/MP 两个产品机、≥6 处手写协议机测试。**不做**：无基准
   支撑的收益不足以支付破坏面。若未来 C2 基准显示 enum 编码热点，再先请用户拍板。
2. **`MpEnumRepr` 的 partial-pin preset**：公开字段字面量已能表达任意组合
   （如 `{wrap: Array2, identity: Auto, unit: Null}` 只用于解码），
   `with_enum_repr` 的 rustdoc 已补示例。**不做**：preset 只省一行、增加 API 面。
3. **`MpFormatConfig::rmp_default()`**：单个 preset 无法同时覆盖 rmp `to_vec`
   （Array 布局）与 `to_vec_named`（MapName 布局）两种对端；且公开 API 不宜嵌
   第三方库语义。**不做**：文档给两行组合
   （`.array_default().with_enum_repr(MpEnumRepr::external_name())` 等）。

### B5 跨语言 typed 消费补测：本轮不做，后续单独安排

现状只实测过 rmp-serde 的 H。可行性评估（`.tmp/enum-quality-plan/PLAN.md` §B5）：
`.tmp/interop-lab` 五语言工具链与 `run-all.sh` 本轮复跑全绿；每语言都已有通用
MP 解码 helper，补 H / NameArray / Auto 三类共需造 4 组 fixture + 每语言一个
enum 分派函数，约 1.5–2 人日；`Bare` 只适合 denco/两段读演示，不作为通用 API
承诺。**决策**：本轮不做，由后续任务单独安排（不阻塞任何代码改动）。

### B6 JSON enum 表示配置：不做，理由更新并记录触发条件

**现状**：`JsonFormatConfig` 只有 `message` 字段；JSON enum 恒为
`{Array2, Name, Null}`（硬编码在产品机里）。serde_json 默认是 externally tagged
（JSON 版 H），因此 JSON 与 serde 生态的 enum 零配置互操作理论上需要 H 形状。

**决策：本轮不做**。理由（更新交接里「避免与 NameArray 同构性丢失」的单条说法）：
① JSON 与 MP `NameArray` 同构是「同一 enum 语义跨格式只差格式层」的基础，引入
JSON H 会制造新的默认不一致；② 真实收益只对 serde_json 成立，其它语言 JSON
enum 本来就要适配层；③ 实现要动 `JsonFormatConfig` 公开字段（breaking）+ JSON
产品机状态机 + 一整套 wire/互操作测试，优先级低于 P3-5/B5/C1/C2。
**触发条件**：用户明确要求 JSON enum 与 serde_json 零配置互操作时，按独立
`JsonEnumRepr::{Array2Name, ExternallyTagged}` 设计（默认保持 Array2Name）。

## 3. C 项决策

### C1 trybuild compile-fail：采纳（quality-infra 实施，离线已验证）

- 可行性已实测：`trybuild 1.0.126` 在本机离线可用——它在 `src/cargo.rs` **硬编码**
  给内层 cargo 加 `--offline`，复制 workspace `Cargo.lock`，内层 target 独立于主
  target；无需 `CARGO_NET_OFFLINE`。探针（8 个 ui 用例）热跑约 1s、`.stderr`
  基线每个 5 行且稳定；重 dev-dep 模拟冷启动约 74s。
- 布局：`denco_macro/Cargo.toml` 加 `trybuild = "=1.0.126"`；`tests/compile_fail_.rs`
  + `tests/ui/*.rs` + 同名 `.stderr`（`TRYBUILD=overwrite` 生成）。
- 用例：三层嵌套、enum payload `Option`、enum payload 数组、0 个 allocator、
  ≥2 个 allocator（避开 P3-5 正在放开的借用用例；`&'a [Inner]` 旧错误用例在
  P3-5a 落地后已可编译，不能作为 compile-fail 基线）。
- 实施归 quality-infra；**落地后在本节回填**：实际用例清单、热/冷耗时、
  `cargo test --workspace --offline` 总耗时变化。

### C2 基准：采纳自写 `std::time` harness，不引入 criterion

- criterion 离线可编译（实测 `cargo bench --offline --no-run` 冷 2m15s），但会给
  **所有** `cargo test` 的冷构建增加 ~13 个 dev-dep（实测即使只跑单个 test
  target 也会编译未被引用的 dev-dep），且三个固定场景不需要统计检验/绘图。
- 方案：`mp_denco/benches/{window_,enum_auto_}.rs` + `[[bench]] harness = false`；
  1 字节窗口大对象、enum Auto 探测开销；编译时间对比用 `denco/scripts/compile_time.sh`
  （`cargo clean` + 3 次 `--no-run` 取中位 + `--timings` 归因），不放进 bench。
- 实施归 quality-infra；**落地后在本节回填**：基准文件、首次 `cargo bench --no-run`
  耗时、三组基线数字。

### C3 P2 残余：只做 enum payload 固定数组/owned 切片

- **(a) 三层嵌套容器**：当前只支持一层内联序列（`NestedSeq`/`MapNestedSeq`），
- **补充（2026-12-06）**：三层嵌套的根因是 derive 扁平 schema 而非原语限制，正确抽象（递归 schema + 可组合容器子机）与迁移路径已记录于
  [`2026-12-06-recursive-container-schema.md`](2026-12-06-recursive-container-schema.md)；实施后本条「不做」自然关闭。
  三层在 schema 直接报错；支持它需要新增一层变体或递归化 `WireShape`（失去
  `Copy`，波及数十处生成点），估 1.5–2.5 人日、中风险。**不做**（P2 残余优先级低）。
  触发条件：用户确有 `Vec<Vec<Vec<T>>>` 需求时再按「新增 `NestedSeq3` 变体」实施。
- **(b) HashMap/HashSet 的 no_std 等价物**：`alloc` 没有 HashMap/HashSet，Rust 也无
  标准 no_std 等价物；derive 生成物直接引用 `::std::collections::*`，
  `abs_denco` 的 `std`/`alloc-collections` feature 在 v0.2 message 层是空集。
  **不做新容器**：no_std 用户用 `BTreeMap`/`BTreeSet`（wire 同构），并注意
  HashMap 迭代顺序随机、编码字节不确定，不适合需要稳定 wire 的场景。
  可选低成本增强（暂缓）：生成物改为「保留用户书写路径」，使第三方
  `hashbrown::HashMap` 可用（约 0.5–1 人日，wire 不变）。触发条件：出现 no_std +
  hashbrown 的实际用户需求。
- **(c) enum payload 的数组/借用/owned 切片与 payload 位置 `Option<容器>`**：
  - 固定数组 `[T; N]` 与 owned 切片 `Box<[T], A>`/`Rc`/`Arc`：schema 能产出对应
    `WireShape`，但 payload 生成物在 expander 阶段显式拒绝（wire 语义明确，是
    「seq 头 + 元素」）；**本轮做**（估 0.5–1 人日，低风险），**必须等 P3-5 提交后**
    （改动落在 `denco_macro/src`，与并行会话同文件）。
  - 借用 payload（`&'a str`/`&'a [T]` 等）：归 P3-5 统一放开（schema 入口即拒），
    不在本轮专项做。
  - newtype/tuple payload 位置的 `Option<容器>`：不只是代码限制——fixed-arity
    union 用 `nil` 表 `None` 会与 unit payload / `Option` null 语义纠缠，需先设计
    代表法；**不做**。（struct variant **字段**位置的 `Option<容器>` 已支持，勿混。）

### C4 收口命令清单：确认可用

本轮实测：`cargo test --workspace --offline`（28 targets / 310 passed，热 7.6s）、
`cargo clippy --workspace --all-targets --offline`、`cargo doc --workspace
--no-deps --offline`（`RUSTDOCFLAGS=-D warnings`）、两个 `serde-interop` 条件测试
（json 13 / mp 11 全通过）、`rustfmt --check`、`python3 format_use_imports.py
--check denco`（全部合规，91 文件，约 1–2 分钟）。新增 trybuild 后仍可离线：
冷启动 +45–60s、热 +1–3s，500s 预算有余量；criterion 不引入。`Cargo.lock` 被
`.gitignore`忽略，新增 dev-dep 不产生被跟踪文件改动。

## 4. 后果与开放问题

- 本轮**零公开 API 变更**（全部为注释/文档/测试/新测试文件），因此没有 breaking
  面；`abs_denco` 的过时 `Skip` 注释清理属文档修正，不改变行为。
- 未来触发条件已逐项记录（B1 pin、B6 JSON enum、C3(a) 三层嵌套、C3(b) hashbrown
  路径保留、B4 动作合并需基准支撑）。
- 与 P3-5 的衔接：P3-5 正在把借用输出放开到更多位置；B2 的「非 Bare 配置拒绝裸
  标识」用例与 P3-5 无关可长期保留；凡依赖「借用位置被拒绝」的 ui/错误断言都
  不应固化为长期基线。
- 文档一致性：已同步修正 `2026-12-05-mp-enum-orthogonal.md` §2/§3.5/§7、
  `2026-12-05-serde-interop-conditional-tests.md`，以及 `abs_denco`/`mp_denco`
  中「Skip 未实现」「v1 只实现…」等过时表述；旧交接提示词按 README 约定归档。
