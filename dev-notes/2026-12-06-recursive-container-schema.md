# 递归容器 schema 与可组合容器子机（任意层嵌套容器的正确抽象）

> **当前结论（2026-12-06，定稿于
> [#1](https://github.com/ljsnogard/denco.rs/issues/1)；S1–S4 已实施）**：denco 的
> **原语层本来就支持任意层嵌套容器**——token 动作协议（`TokenEvent` /
> `DecodeAction` / `ElemKind`）与格式产品机内部都是递归栈结构。历史上「一层层支持
> 嵌套容器」的限制来自 **derive 的扁平 schema（`WireShape` 枚举）与内联状态机生成
> 方式**，不是 wire 或原语的限制。收口方向是：把 schema 改成**递归代数**，并把容器
> 解码/编码做成**可组合的子机**（与用户类型子机同一套 `TrMessageDecoder` /
> `TrMessageEncoder` 组合方式），从而线性支持任意深度、消除「位置 × 容器 × 元素」
> 的笛卡尔积变体。
>
> **实施结果**：S1–S4 全部完成（分支 `feat/recursive-container-schema`，基线
> `2677359` → S1 `f30b781` / S2a–S2e 7 批 / S3 CP1–CP3 / S4 CP1 `861033b`）。
> `Wire` 递归树是唯一 schema 表示、`WireShape` 与 `GEN_FLAGS` 已删除；容器
> 解码/编码全部由可组合子机承担；三层及以上嵌套、数组元素容器、`Vec<&'a [T]>`
> （每元素一份借用切片）、map value 多层嵌套、包装内部借用切片均已放开（S4）。
> 最终验收：`cargo test --workspace --offline` **440 passed / 0 failed / 6 ignored**，
> clippy 0 warning、doc `-D warnings` 通过、ui 8/8。详见本文 §0/§4 与
> `.tmp/recursive-container/PLAN.md`（未跟踪的实施计划）。

> **问题跟踪与定稿（2026-12-06 起 issue-first）**：本问题由
> [#1](https://github.com/ljsnogard/denco.rs/issues/1) 跟踪；**方案取舍、范围与最终
> 决策在 issue 内讨论定稿**。本文只保留根因/候选方案/迁移路径的技术摘要与 agent
> 阅读指引；与 issue 或最新代码冲突时，以 issue 与代码为准。

---

## 0. 实施状态与最终结果（S1–S4，2026-12-06）

| 步 | 内容 | 结果 |
| --- | --- | --- |
| S0 | 手写 probe 验证方案 A（递归 schema + 可组合子机、`A: 'l`、工厂泛型） | 11 probe 测试绿；计划/风险定稿于 #1 |
| S1 | 递归 `Wire` + `ElemSite` 内部替换；生成器暂走扁平兼容投影 | 全量零回归；`f30b781` |
| S2 | 子机并存 + 7 批切换（`leaf_seq` / `user_seq` / `borrowed_slice` / `nested` / `map` / `array_wrapper` / `enum_payload`），每批双路径对照 | 7 批全切；`42f8534`…`12a89cd` |
| S3 | 删除扁平表示：`GEN_FLAGS` → 扁平专用收集器/状态/arm → `WireShape` | `WireShape`/`GEN_FLAGS` 归零；净 −10k 行；`4766d69`/`da212a0`/`7113e51` |
| S4 | 放开任意深度/位置组合 + 文档/bench 收口 | ①–⑥ 放开、语义未定项保持拒绝；`861033b`（CP1）+ 本 CP2 |

**最终能力（定稿于 #1）**：

- 任意深度嵌套容器：`Vec<Vec<Vec<T>>>`、四层、`Vec<Vec<[T;N]>>`、`[Vec<T>;N]`、
  `Vec<Vec<BTreeMap<K,Vec<T>>>>`、`BTreeMap<K,Vec<Vec<T>>>` 等（递归树 +
  逐节点子机，wire 与手写嵌套一致）；
- 数组元素容器 / 借用切片元素（`[&'a [T]; N]`、`Vec<&'a [T]>` /
  `Vec<&'a [Inner]>`「每元素一份借用切片」）/ 包装内部借用切片
  （`Box<&'a [T]>` / `Box<&'a [Inner]>`）；
- map value 多层嵌套（不含借用：map value 借用仍为语义未定项）；
- 剩余语义未定项**保持拒绝**（未随重构放开）：map value 借用、enum payload
  `Option<容器>` / 借用容器 / 嵌套序列、`Option<Option<T>>`、包装内部嵌套容器、
  三层以上容器里的用户类型元素（接线属后续阶段）——完整清单与理由见
  [`crates/denco_macro/src/lib.rs`](../crates/denco_macro/src/lib.rs) 的 crate 文档
  「暂不支持」段与 #1 的 S4 收口评论。

**代价与后续优化**：每节点一份子机定义使同一 derive 的生成代码比扁平内联路径大
（同形态 probe：展开字节约 +45%，见 `.tmp/issue-comments/s4.md` bench 段）；
后续优化方向是「每 derive 按容器种类共享一份机器定义」（同一 `Vec` 模板复用到多个
字段/类型），不在 S4 实施。

## 1. 背景：限制在哪一层

### 1.1 原语层是递归的（证据）

格式/语义协议没有「深度」概念，只有「当前请求读什么」与「读完发什么事件」：

- [`TokenEvent`](../crates/abs_denco/src/message/primitives_.rs)（约 226–292 行）：
  `StructBegin` / `StructEnd`、`SeqBegin` / `SeqEnd`、`MapBegin` / `MapEnd`、
  `EnumBegin` / `EnumEnd`、`Value` / `Null` / 字段名 / variant 标识等；
- [`DecodeAction`](../crates/abs_denco/src/message/primitives_.rs)（约 336 行起）：
  `NeedStructBegin` / `NeedSeqBegin` / `NeedMapBegin` / `NeedEnumHead` /
  `NeedElemOrEnd` / `NeedValue` / `NeedFieldOrEnd` / `NeedEntryOrEnd` …；
- [`ElemKind`](../crates/abs_denco/src/message/primitives_.rs)（约 295–330 行）：
  `Value(TokenKind)` / `Struct{key_width}` / `Seq` / `Map` / `Enum`——
  元素位置的下一个 token 形状**可以再是容器**；
- [`DecodeAction::elem_kind()`]（`primitives_.rs:492`）把任意子机的 `start()` 动作投影
  成 `ElemKind`；[`DecodeAction::or_null()`]（约 502 行）把「容器开始」改写成
  「容器头或 null」析取——这两个 helper 已经是**对子机类型无关**的组合原语；
- 格式产品机内部用**容器帧栈**推进：JSON 是
  [`JsonDecodeState.stack_: Vec<ContainerFrame>`](../crates/json_denco/src/message/decode_.rs)
  （约 458 行；push 点在 921/939 行附近），MP 同构
  （[`crates/mp_denco/src/message/decode_.rs`](../crates/mp_denco/src/message/decode_.rs) 约 611 行）；
- JSON / MessagePack 都是自定界 wire：嵌套序列/映射/struct 的边界由格式自身表达，
  不需要 schema 提供深度信息。

因此「3 层嵌套」在协议上**没有任何歧义或不可表达能力**：`NeedElemOrEnd{elem: Seq}` →
`SeqBegin` → 再请求子序列……递归即可。

### 1.2 derive 层是扁平的（限制真正的来源；S1–S3 已删除该表示，本节为历史）

[`crates/denco_macro/src/schema_.rs`](../crates/denco_macro/src/schema_.rs) 的类型分析结果
`WireShape` 是**封闭扁平枚举**：每一种嵌套形态是一个专门变体，而不是递归结构：

- `NestedSeq { container, elem_optional, inner_container, inner_elem_optional, inner, … }`
  （约 616–640 行）——语义是「外层序列 + **恰好一层**内联序列」；
- `MapNestedSeq`（约 769 行）、`VecMap`（约 641 行）同理，各自只表达固定层数；
- 文档与门禁明确写「三层及以上嵌套暂不支持」（约 623、1840、1958 行的报错）。

生成物侧（[`crates/denco_macro/src/decode_.rs`](../crates/denco_macro/src/decode_.rs)）为每种
形态准备了专用结构与分支，例如 `StructNestedChildDec`（约 646 行）、
`StructMapNestedChildDec`、`build_nested_*` 系列 arm；父 parser 是一个**按字段下标
扁平索引**的单一状态 enum（`SeqOwned(usize)` / `SeqUser(usize)` /
`NestedOuterStart(...)` 等），嵌套解码是**内联在字段 arm 里**的专用代码。

于是每多支持一层，不是「组合已有能力」，而是「再写一批变体 + 状态 + 槽位 + arm」；
组合数随 外层容器种类 × 内层容器种类 × 元素种类 × Option 位置 × allocator 形式
爆炸。这是为什么历史上只能一层层加，且这一策略不 scalable 的根因。

### 1.3 为什么用户类型可以任意深度，容器不行

- 用户类型有 derive 生成的**入口**（`denco_decoder` / `denco_decoder_in`），父机可以
  把子机当**类型参数**持有：`Option<__C0>` 子机槽 + `__CVF0: Fn(&MessageConfig) -> __C0`
  工厂泛型（见 `2026-12-05-derive-user-entry.md` §6.2）。子机组合是静态、单态、
  无 `dyn`、无装箱的，所以嵌套深度不限（已测两层与跨模块）。
- **容器没有自己的 decoder 入口**：`Vec<T, A>` / `BTreeMap<K, V, A>` 不是用户类型，
  没有 derive 可生成的状态机；当前实现只能把容器逻辑**内联**进父机。

结论：问题本质是「容器缺少与用户类型同级的**可组合子机形态**」，而不是「容器不能嵌套」。

### 1.4 历史原因（为什么当初一层层做）

P2/P3 的交付顺序是：`Vec<leaf>` → `Vec<User>` → `Vec<Option<User>>` →
一层 `Vec<Vec<T>>` → map 元素 → enum payload 容器 → 借用切片……每一步都是
「在扁平枚举上再加一个具体变体」；这条路单步成本最低、生成代码单态可读，
优先把借用/allocator 等更高优先级项收口。它是**局部最优**：先可用、后正确抽象。
当时已在文档里把三层嵌套、`[Inner;N]`、`Vec<&'a [T]>` 等列为「暂不支持」并标注属
P2 残余，但未成体系地归因到「容器不可组合」这一根因。

### 1.5 由同一根因派生的限制清单（历史；前四项已随 S1–S4 消除，最后一项文档面已更新）

| 现状限制 | 根因 |
| --- | --- |
| 三层及以上嵌套容器（`Vec<Vec<Vec<T>>>`） | `WireShape` 只有一层内联变体 |
| `[Inner; N]` / `Box<[Inner]>` 出现在容器/数组/enum payload | 「位置 × 元素形态」需要新变体，扁平枚举不组合 |
| `Vec<&'a [T]>`（每元素一份借用容器） | 借用累积状态不能作为元素级子机复用 |
| map value 位置借用 / `Option<容器>` payload | 位置语义（`ElemSite`）散落在各变体，无法递归携带 |
| 数组元素位置的嵌套容器 | 同上 |
| 三层嵌套相关的 compile-fail ui 用例与文档承诺面 | 限制的文档表现 |

---

## 2. 候选方案

### 方案 A：递归 schema + 可组合容器子机（推荐）

把 schema 改成递归代数；为「容器/包装/叶子/借用叶子」生成（或例化）**实现
`TrMessageDecoder` / `TrMessageEncoder` 的子机类型**，父机像组合用户类型一样组合它们。
嵌套深度由类型结构决定，生成代码量随类型结构线性增长，任意深度自然成立。

### 方案 B：运行时通用容器状态机 + 元素句柄

在 `abs_denco` 里实现一份运行期通用的 `SeqDec` / `MapDec`，按 `ElemKind` 分派元素；
元素解码通过 trait object 或 enum handle。derive 只负责生成元素/用户类型子机。
优点是宏改动小；缺点是引入运行期分派/装箱、与当前「静态单态、生成物全静态」的
架构不一致，且 `A: Allocator` 的泛型上下文难以擦除。

### 方案 C：宏内递归 inline 展开

宏按类型结构递归展开每层容器为 inline 代码。绕开新子机类型，但生成代码随嵌套深度
指数/快速膨胀（同 `Vec<Vec<T>>` 的每个组合都要一份），编译时间与代码体积不可接受。

### 方案 D：继续扁平枚举加变体（现状延续）

每遇到一种新组合就加变体 + 状态 + arm。单步便宜、无风险，但组合爆炸，
无法覆盖「任意深度」，且每个新位置都要重复实现 Option/allocator/借用语义。
**明确拒绝**。

| 维度 | A 递归+子机 | B 运行时通用机 | C 宏内展开 | D 继续加变体 |
| --- | --- | --- | --- | --- |
| 任意深度 | ✅ 线性 | ✅ 线性 | ✅ 但代码爆 | ❌ 组合爆炸 |
| 单态/无 dyn | ✅ | ❌（需动态分派） | ✅ | ✅ |
| 宏改动面 | 大 | 小 | 中 | 小/持续 |
| 运行期成本 | 与现有一致 | 多一次分派/装箱 | 从优 | 从优 |
| 长期维护 | 一次收敛 | 双轨（宏 + 运行时） | 差 | 差 |
| 与现有架构一致性 | 高（复用用户类型子机模式） | 低 | 中 | 高但劣化 |

**推荐方案：A**（最终由 [#1](https://github.com/ljsnogard/denco.rs/issues/1) 定稿）。方案 B 可作为「若宏改造风险失控时的过渡」，但不作为目标形态；
C/D 拒绝。

---

## 3. 目标设计

### 3.1 递归 `Wire` 代数（schema 内部表示，非公开 API）

```text
Wire =
  | Leaf(TokenKind)                       // 标量 / String / () 等
  | Bytes { mutable: bool, borrowed: bool }
  | Str { borrowed: bool }
  | Slice { mutable, elem: Box<Wire> }    // &'a [T] / &'a [Inner]；elem=Leaf/User 均可
  | Seq { container: SeqKind, alloc: AllocKind, elem: Box<Wire> }
  | Array { len: usize, elem: Box<Wire> }
  | Set { container: SetKind, elem: Box<Wire> }
  | Map { container: MapKind, alloc: AllocKind, key: Box<Wire>, value: Box<Wire> }
  | Wrapper { kind: WrapperKind, alloc: AllocKind, inner: Box<Wire> }   // Box/Rc/Arc
  | OwnedSlice { container: OwnedSliceKind, alloc: AllocKind, elem: Box<Wire> }
  | User(UserRef)                          // 已派生用户类型
  | Enum(EnumRef)
```

- `Option<...>` 不再产生 `Wire` 变体：由**位置语义**的 `optional` 标志表达
  （字段缺省 / 元素位置 null / payload null 的语义不同，见 3.2）。
- 内层 allocator 与借用策略随递归节点携带，不再要求「先有内层 allocator 字段
  才能在扁平变体里传递」；`AllocKind` 保持现有三态 `None→Global` /
  `Param(A)→provider` / `Concrete(T)→Default`。
- `Wire` 需要 `Box` 递归；现有 `WireShape` 的 `Copy` 约束（为便宜复制）要放弃或
  改为按需 `Clone`；这是内部类型，无公开 API 影响。

### 3.2 位置语义 `ElemSite`（递归必须携带的上下文）

扁平变体里隐含散落的信息应收敛为一个显式的上下文记录，随递归向下传递：

```text
ElemSite {
  position: Field | SeqElem | ArrayElem | MapKey | MapValue | WrapperInner
          | EnumNewtypePayload | EnumTupleElem | EnumStructField,
  optional: bool,          // 该位置是否接受/表达 null（与字段缺省语义区分）
  alloc: AllocKind,        // 该层容器/包装的 allocator
  borrow: BorrowPlan,      // CopyIntoArena | AccumulateAndLeak | EncodeOnly
}
```

现有语义必须逐条映射过来，避免重构引入行为差异：

- 字段位置 `Option<T>`：Absent 缺省 vs Null 显式 null（`OptionRepr`）；
- 元素位置 `Option<Inner>`：显式 null 走 `ElemKind` + `allow_null`；
- enum payload 的 `Option`：当前拒绝（三态语义未定），重构后是否放开需**单独决策**，
  不要顺手改语义（见 `2026-12-05-p2-containers-and-allocator.md` §3.3）；
- `#[denco(default)]` 只在字段位置有意义；`&mut [T]` 无 `Default` 仍拒绝；
- 内层 allocator 的 provider 每次 `alloc()` 在 `A = &'a Arena` 下返回同一 arena 句柄
  （既有结论，见 `2026-12-01-v0.2-sans-io-and-allocator.md` §8.7）。

### 3.3 统一子机代数（A 方案的核心）

`TrMessageDecoder`（[`crates/abs_denco/src/message/decoder_.rs`](../crates/abs_denco/src/message/decoder_.rs)）
的 `start()/on_event()/finish()` 与 `Output` 关联类型**足以表达容器子机**：

```rust
// 目标形状（示意；由宏生成或由 abs_denco 提供泛型实现）
struct SeqDecoder<E: TrMessageDecoder, A: Allocator, P: AllocProvider<A>> {
    elem_factory: EF,           // 复用用户类型子机工厂模式
    active: Option<E>,
    buffer: Vec<E::Output, A>,
}
impl<E, A, P> TrMessageDecoder for SeqDecoder<E, A, P> {
    type Output = Vec<E::Output, A>;
    // start() -> NeedSeqBegin；on_event(SeqBegin) -> 创建首个子机并请求
    // child.start().elem_kind()；子机 Done -> push + 创建下一个；SeqEnd -> finish
}
```

这样「容器」和「用户类型」在父机眼里是**同一种东西**：一个
`TrMessageDecoder<Output = X>` + 一个工厂闭包。父机代码不再区分「内联容器」与
「子机」，`NestedSeq` 等专用状态、`StructNestedChildDec` 等专用收集器都可以删除。

编码侧同构：`TrMessageEncoder<'v>` 的 `next()/ack()` 足以让 `SeqEncoder` 产出
`WriteSeqBegin`/`WriteSeqEnd`，元素由子 generator 产出（`WriteSeqElem` /
`WriteValue` 等既有动作，见 `crates/abs_denco/src/message/primitives_.rs:557` 起的
`EncodeAction`）。容器的长度可先求得（编码侧已知切片/容器长度，无需探测）。

叶子同样可子机化：一个 `LeafDecoder<TokenKind>` 实现 `TrMessageDecoder<Output = T>`，
`start()` 返回 `NeedValue(kind)`，`on_event(TokenEvent::Value(v))` 完成；借用叶子
（`&'a str`/`&'a [u8]`/`&'a [T]`）是携带 arena provider 的叶子机。这样**每个节点
都是子机**，递归组合自然完成，`ElemKind` 只是 `child.start().elem_kind()` 的投影。

`Option` 不需要新机制：`OrNull<C>` 适配器把子机返回的容器开始动作经
`or_null()` 改写为析取动作，收到 `TokenEvent::Null` 时输出 `None`、收到容器事件时
路由给子机——这正是现在对用户类型子机已用的手法（`or_null()` 已存在），
只是改成对所有子机一致可用。

### 3.4 生成物形态变化（内部，无公开 API 破坏）

- 父 parser 的 `state_` enum 只保留「字段/变体阶段」级状态，不再有每种容器的专用状态；
- 每个出现过的容器类型（按 `Wire` 节点实例化）在展开处构造一个子机（泛型由类型推断
  填充，与用户类型子机完全相同，不命名 opaque 类型）；
- allocator/provider 通过工厂闭包捕获 provider 克隆，与现有
  `child_factory_expr_` 一致；`A: 'l`、元素 outlives（`T: 'l`）等约束按递归节点
  逐层生成；
- wire 完全不变：所有现有测试（310+ 回归、1 字节窗口、异步、serde-interop、
  enum 24 组合、借用全矩阵）是等价性判据。

### 3.5 与当前限制的关系（S4 实施后回填）

- 任意层嵌套容器：递归自然支持，「三层及以上」门禁与 ui 用例已删除；
- `[Inner; N]` / `Box<[Inner]>`（S2 batch 6/7 已支持）、`Vec<&'a [T]>` /
  `Box<&'a [T]>` / 数组元素容器（S4 放开）：不再需要「位置 × 元素」的新变体，
  由 `ElemSite` 递归携带 + 逐节点子机组合；
- `Option<容器>` payload、map value 借用、enum payload 借用容器等**语义未定**项
  不因重构自动放开：语义决策与代码能力解耦，仍按既定边界显式拒绝，直到单独拍板
  （#1 已记录为遗留项）。

---

## 4. 分步迁移路径（每步可独立验证、wire 不变）

| 步 | 内容 | 验收 / 状态 |
| --- | --- | --- |
| **S0 probe**（`.tmp`，不入库） | 手写验证：一个泛型 `SeqDecoder<Leaf/User/子容器>` 实现 `TrMessageDecoder`，被父机以字段子机方式组合；`Vec<Vec<Vec<u64>>>` 的 JSON/MP 1 字节窗口往返；`A = &Bump` 与借用叶子组合；`Output = Vec<T, A>` 的 allocator 传播 | ✅ 完成（probe 11 测试绿；结论定稿于 #1） |
| **S1 递归 schema（内部替换，行为不变）** | 新增递归 `Wire` 与 `ElemSite`；把现有 `analyze_type_` 的产物**归一化映射**成递归树；生成器暂时仍走旧扁平路径（用「递归树→旧形态」的兼容投影） | ✅ `f30b781`；全量零回归 |
| **S2 子机并存 + 逐类切换** | 实现叶子机/序列机/包装机/map 机；按「leaf 序列 → 用户类型序列 → 一层嵌套 → map → enum payload」逐类切换到递归路径，每类双路径对照（wire、1 字节、异步） | ✅ 7 批全切（`42f8534`…`12a89cd`）；每批全量绿 + 旧/新对照 |
| **S3 删除扁平嵌套实现** | 删除 `NestedSeq`/`VecMap`/`MapNestedSeq`/`StructNestedChildDec` 等专用变体、状态与 arm；递归路径唯一 | ✅ `4766d69`/`da212a0`/`7113e51`；`WireShape`/`GEN_FLAGS` 归零、ui 零 diff |
| **S4 放开与收口** | 放开任意深度与位置组合；逐项评估 `[Inner;N]`、`Vec<&'a [T]>`、map value 借用（能力已具备，语义边界单独决策）；bench 对比编译时间/生成代码体积；文档承诺面（`crates/denco_macro/src/lib.rs`、allocator §8.7、p2 §4）更新 | ✅ ①–⑥ 放开、语义未定项保持拒绝；`861033b` + CP2；全量 440 passed、条件互操作/clippy/doc 全绿 |

**回退策略**：S1–S2 期间保留旧扁平生成路径作为内部开关（不必是公开 feature，
可用宏内部 cfg/双入口）；任一形态切换出现回归，回退该形态到旧路径，不影响已切换部分。
S3 之后回退需 revert 提交。

---

## 5. 风险清单

| id | 风险 | 缓解 |
| --- | --- | --- |
| R1 | 宏改动面大（`decode_.rs` 8.8k 行 / `encode_.rs` 5.6k 行 / `schema_.rs` 2.5k 行） | 双路径并存 + 逐类切换 + 全量回归作为门禁 |
| R2 | 泛型/生命周期约束传播：子机 `Output` 含 allocator 参数、`A: 'l`、元素 outlives、provider `Clone` | 直接复用用户类型子机已验证的约束生成逻辑；S0 probe 先验证最难的借用+allocator 组合 |
| R3 | 位置语义回归：Option 字段/元素/payload 三态、`default`、count mismatch、null 与缺省区分 | `ElemSite` 显式建模 + 逐位置对照测试（P2/P3 已有全矩阵可复用） |
| R4 | 编码侧 `EncodeAction<'v>` 的借用生命周期（容器 generator 借出元素引用） | 编码侧最后切换；先 decode 后 encode，各自独立可回退 |
| R5 | 生成代码体积/编译时间（泛型例化数增加） | S4 用 `scripts/compile_time.sh` 与 bench 量化；必要时对重复容器类型复用同一个生成子机类型 |
| R6 | trybuild/ui 快照与「暂不支持」文档承诺面同步 | S3/S4 统一重生成并 review diff；dev-notes 同步 |
| R7 | 借用策略（即时拷贝 vs 累积 leak）在递归叶子/切片上丢失语义 | `BorrowPlan` 仅在叶子/切片节点生效，容器节点只负责转发；借用全矩阵回归 |

---

## 6. 工作量、优先级与触发条件

- **工作量估计**：S0 0.5 天；S1 0.5–1 天；S2 1–1.5 天；S3 0.5 天；S4 1 天；
  合计约 **3.5–4.5 人日**（含测试，不含条件互操作扩展）。风险主要集中在 S2 的
  逐类切换与生命周期约束，S0 probe 可显著降险。
- **优先级**：高于继续给扁平枚举加变体（D 方案），低于修复真实缺陷。
  当前扁平路径可继续工作；本重构解决的是**抽象债与能力天花板**，应在下一个
  计划周期优先于「再支持某一位置的借用/容器组合」。
- **触发条件**：① 用户需要三层及以上嵌套容器/数组元素容器/每元素借用容器；
  ② 计划新增任何「位置 × 容器 × 元素」组合（单点成本已开始高于重构摊销）；
  ③ 下一次 macro 大改（如 P4 placement / 零拷贝借用）之前，避免在旧结构上再叠功能。
- **本轮范围**：仅本文档。实施时按 S0 先出 probe 结论，再排期。

---

## 7. 参考索引

- 原语/动作：`crates/abs_denco/src/message/primitives_.rs`（`TokenEvent` ~226、`ElemKind`
  ~295、`DecodeAction` ~336、`elem_kind()` ~492、`or_null()` ~502、
  `EncodeAction` ~557）
- 用户类型子机组合：`dev-notes/2026-12-05-derive-user-entry.md` §6.1–§6.2
- 递归 schema 与子机（现行）：`crates/denco_macro/src/wire_.rs`（`Wire`/`Node`/`ElemSite`）、
  `schema_.rs`（`analyze_node_`）、`dec_machine_.rs` / `enc_machine_.rs`（可组合容器
  子机）。历史扁平实现的 `NestedSeq`/`VecMap`/`MapNestedSeq`/`StructNestedChildDec`
  等已在 S3 删除（行号引用仅对基线 `2677359` 有效）
- 格式产品机容器栈：`crates/json_denco/src/message/decode_.rs` ~458/921/939、
  `crates/mp_denco/src/message/decode_.rs` ~611
- allocator 上下文与内层 allocator：`dev-notes/2026-12-01-v0.2-sans-io-and-allocator.md`
  §8.7
- 容器支持历史与语义边界：`dev-notes/2026-12-05-p2-containers-and-allocator.md`
  §1–§4；enum payload 容器边界：`dev-notes/2026-12-05-enum-quality-and-tooling.md` C3
- 此前把三层嵌套列为「不做」的决策：`2026-12-05-enum-quality-and-tooling.md` §C3(a)
  （本文件给出替代路径，实施后该项自然关闭）
