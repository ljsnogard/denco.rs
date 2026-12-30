# 开发日志约定

本目录记录 `denco` 项目的**长期设计摘要、技术原理与 issue 指引**；问题跟踪与设计讨论
自 2026-12-06 起统一走 **GitHub Issues**（<https://github.com/ljsnogard/denco.rs/issues>）。
本目录不再作为设计讨论/决策定稿的场所，也不记录进度汇报。

## 问题跟踪与设计讨论（issue-first，2026-12-06 起）

本项目管理约定与工作区 `old-cantare/AGENTS.md` §0/§11 一致。


- **所有新问题、缺口、待决设计细节**：先在 GitHub 开 issue，在 issue 内讨论并定稿；
  issue 是「问题与设计决策」的唯一事实来源。
- **dev-notes 的职责**：
  1. 保留长期稳定的架构结论/原理摘要（如 borrow 契约、enum 正交化、驱动层取舍）；
  2. 告诉 agent「该读哪些 issue」——文档内引用 issue 编号与链接，**不复制可变的
     方案细节**；
  3. 交接提示词只列「必读 dev-note + 必须跟进/关闭的 issue」，不内联会过时的设计细节。
- **回填规则**：issue 定稿后，可把一个稳定、精简的结论摘要回填到对应 dev-note，并标注
  `定稿于 #<issue>`；两者冲突时以 issue 与最新代码为准。
- **目录约定**：正式 crate 源码位于仓库 `crates/`；可复现实验工程位于
  [`experiments/`](experiments/README.md)，已纳入 git，独立 Cargo workspace，不参与
  正式构建。
- **issue 索引**（新增 issue 时在此登记一行；关闭的保留编号并标注状态）：
  - [#1](https://github.com/ljsnogard/denco.rs/issues/1) 设计债：容器嵌套只能逐层扩展
    （derive 扁平 WireShape）→ 递归 schema + 可组合容器子机。
    **状态：已关闭（2026-12-06，S1–S4 已实施并合并，PR #4 / `acfdedf`）**；
    技术摘要与最终能力见
    [`2026-12-06-recursive-container-schema.md`](2026-12-06-recursive-container-schema.md)
  - [#2](https://github.com/ljsnogard/denco.rs/issues/2) MP 整数标识/计数字段的跨语言兼容
    缺口：Go int64 tag（`0xd3`）与 denco 无符号严格性；现状与边界见
    [`crates/denco_demo/docs/MATRIX.md`](../crates/denco_demo/docs/MATRIX.md) §4 #6
  - [#5](https://github.com/ljsnogard/denco.rs/issues/5) 递归容器重构后续：语义未定项
    （map value 借用、enum payload Option、`Option<Option>`、包装内嵌套容器等）、
    旧路径收尾与性能优化；见该 issue 正文。
  - [#6](https://github.com/ljsnogard/denco.rs/issues/6) 驱动层 API 返工：设备侧扩展
    trait + 命名 `*Async`、调用方窗口缓冲、`OkOr` 取消竞速、删除
    `buffex::block_on`、新增 smol 驱动。
    **状态：已关闭（2026-12-06，最终形状提交 `02108c7`，测试 / demo 迁移完成）**；
    技术摘要见
    [`2026-12-06-abs-denco-driver-layer.md`](2026-12-06-abs-denco-driver-layer.md)
  - [#10](https://github.com/ljsnogard/denco.rs/issues/10) 叶子级无 tag 联合原语：
    `TokenKindMask` + `NeedValueOneOf`（不引入 `DecodeAny`）；只支持叶子
    `TokenKind`：整数族允许重叠并按值收敛（`U16|U32` 等），非整数族仍要求
    wire-disjoint；复合变体（struct/vec/map）的无 tag enum 明确不支持。
    **状态：已合并（2026-12-08，PR [#11](https://github.com/ljsnogard/denco.rs/pull/11)）**；
    技术摘要见
    [`2026-12-08-token-kind-mask.md`](2026-12-08-token-kind-mask.md)，交接提示词已
    归档到
    [`v0.2-archived/2026-12-08-next-session-token-kind-mask.md`](v0.2-archived/2026-12-08-next-session-token-kind-mask.md)
  - [#12](https://github.com/ljsnogard/denco.rs/issues/12) derive 自动 untagged：
    eligible 的叶子 enum 默认无 tag；`#[denco(tagged)]` opt-out，
    `#[denco(untagged)]` 严格标记；整数重叠按值收敛，非整数族仍要求
    wire-disjoint。
    **状态：已合并（2026-12-08，PR [#13](https://github.com/ljsnogard/denco.rs/pull/13)）**；
    技术摘要见
    [`2026-12-08-auto-untagged-derive.md`](2026-12-08-auto-untagged-derive.md)
  - [#14](https://github.com/ljsnogard/denco.rs/issues/14) 用户类型 codec trait：
    表达「T 可编码/可解码」的约束。决定走方案 B：`TrEncode` / `TrDecode` +
    `TrEncodeCtx` / `TrDecodeCtx`，只统一入口构造，不改生成的状态机与 wire；
    provider ctx 同时覆盖 `Default` / `Clone` allocator，方法名为
    `encoder_with_ctx` / `decoder_with_ctx`。
    **状态：已合并（2026-12-08，PR [#15](https://github.com/ljsnogard/denco.rs/pull/15)）**；
    技术摘要见
    [`2026-12-08-tr-codec-traits.md`](2026-12-08-tr-codec-traits.md)，交接提示词
    归档在
    [`v0.2-archived/2026-12-08-next-session-tr-encode-decode-traits.md`](v0.2-archived/2026-12-08-next-session-tr-encode-decode-traits.md)。
  - [#8](https://github.com/ljsnogard/denco.rs/issues/8) 恢复 v0.1 的 type-id
    （结构化类型指纹）到 v0.2：公开 API 名称沿用 v0.1，规范输入升级到 v2
    （新增 `BYTES`），`tag`/`tag_width` 不入指纹，`abs_str::String<A>` 由
    `type-id` 下的可选依赖支持。
    **状态：已合并（2026-12-08，PR [#9](https://github.com/ljsnogard/denco.rs/pull/9)）**；
    技术摘要见
    [`2026-12-08-type-id-restore.md`](2026-12-08-type-id-restore.md)；v0.1 历史
    需求归档在
    [`v0.1-archived/2026-11-14-type-id-feature.md`](v0.1-archived/2026-11-14-type-id-feature.md)
  - [#17](https://github.com/ljsnogard/denco.rs/issues/17) `denco_macro` derive 的
    功能缺口：`where` 子句、非 allocator 类型参数与 const 泛型（serde 可迁移性）。
    缺口位于 `crates/denco_macro/src/schema_.rs` 的 `parse_schema_`、`GenericEntry` 与
    生成物 where 拼接；泛型字段还受「派生期展开静态 `Wire` 树」限制。
    **状态：open（2026-12-09 提出）。方案 A 已实现（PR #18）：`where` 子句与任意
    泛型参数保存/透传，allocator 约束可从声明或 `where` 识别。方案 B 已实现：
    必填直接字段 / enum payload 的普通类型参数由父机委托给
    `TrEncode` / `TrDecode` 子机；0 / 1 allocator 共享父 ctx / provider，≥2 个
    allocator 与 `Option<B>` / `Vec<B>` / `Inner<B>` 等非直接位置仍明确报错。**
    定稿与实现见 issue #17 评论、方案 A [PR #18](https://github.com/ljsnogard/denco.rs/pull/18)
    与方案 B [PR #19](https://github.com/ljsnogard/denco.rs/pull/19)。

  - [#20](https://github.com/ljsnogard/denco.rs/issues/20) `denco_macro`：
    map / set 容器的 allocator 与 hasher 支持，以及 `AllocatorClone` 识别缺口。
    实现前 `BTreeMap`/`BTreeSet` 只接受两个泛型实参（allocator 属 P3），且
    allocator 约束识别只匹配 `Allocator`、不匹配当前 nightly BTree 容器要求的
    `AllocatorClone`（`mptp_wire::Headers` 为触发来源，Headers 的其它派生阻塞
    不在本 issue 范围）。**状态：open（2026-12-09 提出）；
    `BTreeMap`/`BTreeSet`/`HashMap`/`HashSet` 的 allocator 与 hasher 已实现并
    合并到 `dev/v0.2.0`（PR [#21](https://github.com/ljsnogard/denco.rs/pull/21)，
    merge commit `f966264`）；**待实际项目验证后再决定是否关闭**。
  - [#22](https://github.com/ljsnogard/denco.rs/issues/22) `denco_macro`：
    自定义 map key（叶子形状用户类型）。限制在四层：schema 白名单、
    `Wire::Map.key` 只能是 `Leaf`、map 子机、公开动作
    `NeedEntryOrEnd{key: TokenKind}`。**状态：已合并（2026-12-09，PR
    [#24](https://github.com/ljsnogard/denco.rs/pull/24)，merge commit
    `458cb5f`）。最终形状：`NeedEntryOrEnd{key: ElemKind}` + `TrMapKey`
    （`: TrDecode`，`KINDS` + `key_ref`）+ `WriteEntryBeginOneOf`；JSON 两侧
    都报 `UnsupportedMapKey`；同时补齐 untagged enum 缺失的 `TrDecode`。**
    技术摘要见
    [`2026-12-09-custom-map-key.md`](2026-12-09-custom-map-key.md)；
    `Headers<A>` 的端到端验证见 #23。
  - [#23](https://github.com/ljsnogard/denco.rs/issues/23) denco derive：
    用户类型手写 codec 不能出现在字段 / payload（用户子机只走隐藏 inherent
    入口），且泛型实参只接受裸 allocator 参数
    （`HeaderVal::Obj(ObjEnvelope<Box<[u8], A>>)` 为触发来源）。
    **状态：open（2026-12-09 提出，从 #22 拆出）。** `PhantomData<T>` 字段
    自动跳过已合并（PR [#25](https://github.com/ljsnogard/denco.rs/pull/25)，
    merge commit `94e9061`，`#[denco(skip)]` 语义不变）；`Headers.alloc_: A`
    的 provider 注入设计**暂时搁置**。
  - [#28](https://github.com/ljsnogard/denco.rs/issues/28) denco v0.3：`TrEncode<T>` /
    `TrDecode<T>` 目标参数化 trait、`AdapterDecode` 适配器协议、`EncodeValue` owned
    编码输出、`initial_value` 与错误附件定稿。**状态：已实现（2026-12-30，`dev/v0.3.0`；待在 issue/PR 复核后合入）**；
    摘要见 [`2026-12-30-v0.3-implementation-decisions.md`](2026-12-30-v0.3-implementation-decisions.md)。
  - [#29](https://github.com/ljsnogard/denco.rs/issues/29) denco v0.3：动态协议
    （`NeedAny*`/`SourceSpan`）、`Value`/`DecodeAny`/`Recording`/`Extension`/`Layer`
    与回溯适配器、`dynamic` feature 门控定稿。**状态：已实现（2026-12-30，`dev/v0.3.0`；待在 issue/PR 复核后合入）**；
    摘要同上。
  - [#30](https://github.com/ljsnogard/denco.rs/issues/30) denco v0.3：独立
    `denco_derive` crate、`as`/`encode_as`/`decode_as` 属性与旧 `denco_macro`
    冻结/迁移定稿。**状态：已实现（2026-12-30，`dev/v0.3.0`；待在 issue/PR 复核后合入）**；摘要同上。
  - [#26](https://github.com/ljsnogard/denco.rs/issues/26) `abs_denco`：
    内置叶子类型缺少 `T → 消息层机器` 的类型级映射（自定义 codec 无法复用/校验
    叶子机器）。**状态：open（2026-12-09 提出）。** 方案 A 已合入 `dev/v0.2.0`
    （`abs_denco::message` 为内置叶子实现 `TrEncode`/`TrDecode`）；方案 B 已在
    `refactor/codec-mapping` 实施：`TrMessageEncoder<'v>` 新增 `type Value: ?Sized`、
    `TrEncode::encoder_with_ctx` 绑定 `Value = Self`、`MpEncoder`/`JsonEncoder`
    收紧为 `TrEncoder<G::Value>`，并补齐编译期错配 UI 测试。

## 命名规则

- 文件名采用 `YYYY-MM-DD-<topic>.md`，例如 `2026-10-18-gat-and-messagepack.md`。
- 同一天同一主题的后续讨论直接追加到对应文件，不另起新文件。
- 每个文件开头用一句话说明当前结论，再按「背景 → 候选方案 → 决策 → 后果」记录因果链
  （设计细节的定稿讨论记在 issue，本目录只留摘要并引用编号）。

## 归档目录

- `v0.1-archived/`：v0.1 阶段的历史设计文档（已过时，仅作追溯）。
- `v0.2-archived/`：v0.2 阶段**已消费的会话交接提示词**与过时设计稿。
- `v0.3-archived/`：v0.3 阶段已消费的会话交接提示词。
- 当前（下一会话）的交接提示词仍放在本目录根，文件名形如
  `YYYY-MM-DD-next-session-<topic>.md`，会话开始后即移入对应版本归档。

## 内容要求

- 优先记录**为什么**这样决策，而不是复述代码。
- 已经过时的方案要标注「已废弃」并说明原因，避免后来者误用。
- 技术决策发生变化时，更新对应文件，不保留互相矛盾的当前结论。
- **设计讨论不在本目录进行**：问题与方案取舍在 issue 内讨论定稿；本目录只保留稳定
  结论摘要、原理与「读哪些 issue」的指引。
