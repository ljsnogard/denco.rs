# MP enum 表示正交化：union 级原语 + 运行时识别（已拍板）

> **当前结论（2026-12-05 用户拍板 A）**：设计文档里的全部 enum 候选表示可以统一
> 表达为三维正交配置——**payload 包裹（`Array2`/`Map1`/`Bare`）× variant 标识
> （`Name`/`IndexMin`/`Tagged`）× unit payload 形状（`Null`/`EmptyArray`/`EmptyMap`/
> `Bare`）。用 union 级原语（`EnumHead`/`EnumEnd`）把 enum 外层表示交给 token 层后：
> derive enum 状态机状态数不变、父机转发/状态逻辑零改动（仅两处形状声明收敛为
> helper）、JSON/默认 MP wire 逐字节不变；解码可按首字节**运行时识别**（Auto）且无
> 字节级歧义；rmp-serde 的 H 形状（unit→`"V"`、payload→`{"V": payload}`）可零配置
> 双向逐字节互操作。用户已确认接受 `abs_denco` 封闭公共枚举的 breaking 变更，
> 分两阶段落地。本设计取代 `2026-12-05-mp-no-tag-compat.md` §5.2/§6 中「NameMap/H
> 留后续独立设计」的结论。
>
> **落地状态（2026-12-05 同日）**：阶段 1 已提交 `d9d46f1`（默认 wire 不变的
> union 级原语 + derive/JSON/MP 适配），阶段 2 已提交 `4593c2e`（`MpEnumRepr`
> 三维配置 + `Map1`/`Bare`/`Auto` + rmp H preset）；全量 28 target / 310 用例、
> `mp_denco --features serde-interop`、clippy/doc/rustfmt/导入检查全绿。

---

## 1. 背景

现状（本轮基线 `8b6200f`）：

- MP enum 恒为 `[variant, payload]` 二元数组；variant 标识已有 opt-in
  `MpVariantRepr::{Tagged, NameArray, IndexMin}`（默认 `Tagged`）。
- `NameMap`（`{"V": payload}`）与 rmp-serde 默认形状 H（unit→`"V"`、payload→
  `{"V": payload}`）无法实现：derive 生成物在 enum 的 Start/UnionEnd 硬编码了
  `WriteSeqBegin{2}` / `WriteSeqEnd` / `NeedSeqBegin` / `NeedSeqEnd`，产品机看到
  `WriteSeqBegin` 时无法区分「enum 的 2 元数组」与普通二元数组/元组。
- 旧结论（B1 代码影响分析）：要么扩展封闭公共枚举（breaking），要么产品机延迟
  写头（脆弱）。本次用户提出「把候选表示归纳为正交选项，用 `EnumHead`/`EnumEnd`
  抽象让父机不感知 token，并做运行时识别」——spike 实测证明成立，故拍板正式落地。

## 2. 目标 / 非目标

**目标**

1. union 级原语表达 enum 的「开始 / 标识 / payload / 结束」，derive 不再硬编码
   2 元数组；
2. 产品机按三维正交配置选择 wire（见 §3.1），同一抽象覆盖设计文档全部候选；
3. 解码支持按首字节运行时识别（`Auto`），并可用轴 pin 排除不接受的表示；
4. 默认 wire（JSON `["V", null]`、MP `Tagged`）逐字节不变，新能力 opt-in；
5. 父机（struct 字段 / 容器元素 / `Option` / 嵌套 enum）零 wire 知识。

**非目标**

- 不改变 `UnknownPolicy::Skip` 与 enum 的交互（**更正**：`Skip` 早已实现，见
  `2026-12-05-enum-quality-and-tooling.md` §B3；`wrap = Bare` 的 payload variant
  与 `Skip` 互斥的文档约定亦见该文）；
- 不为「enum 作为 map key」等非 leaf key 场景提供支持；
- 不追求除 rmp-serde H 外的 typed 默认映射（C++/Go/C#/TS 仍需对端手写分派）；
- 本轮不改变「MP 默认布局/表示是否改为兼容形态」（维持 opt-in）。

## 3. 方案

### 3.1 三维模型

```
shape(variant) = if variant 是 unit { unit 形状 } else { wrap }
identity 对 unit 与 payload 都生效
```

| 轴 | 取值 | 说明 |
| --- | --- | --- |
| 包裹 `EnumWrap` | `Array2` / `Map1` / `Bare` | `[id,payload]` / `{id:payload}` / id 后直接跟 payload（C3 流式，非自定界） |
| 标识 `EnumIdentity` | `Name` / `IndexMin` / `Tagged` | str 名 / 最小编码整数索引 / 固定宽度 FNV tag（denco 私有） |
| unit `EnumUnit` | `Null` / `EmptyArray` / `EmptyMap` / `Bare` | unit 留在包裹内写 nil/[]/{}，或脱出包裹只写标识（rmp H） |

**第三维不是乘积**：`unit = Bare` 让 unit variant 脱出包裹，同一 enum 内 unit 与
payload variant 的包裹形状可以不同。rmp H = `{Map1, Name, Bare}`。

### 3.2 `abs_denco::message`：union 级原语（用户已确认 breaking）

```rust
pub enum EnumWrap { Array2, Map1, Bare }

pub enum TokenEvent<'k> {
    // ...既有...
    /// 进入 enum union；`wrap` 是 token 层实际选择的包裹形状（诊断用）。
    EnumBegin { wrap: EnumWrap },
    EnumEnd,
}

pub enum DecodeAction {
    // ...既有...
    NeedEnumHead,
    NeedEnumHeadOrNull, // 容器型 Option<enum>
    NeedEnumEnd,
}

pub enum EncodeAction<'v> {
    // ...既有...
    /// 写 enum 头；`has_payload` 是该 variant 是否携带 payload（unit 维度所需）。
    WriteEnumHead { has_payload: bool },
    WriteEnumEnd,
}

pub enum EncodeAck { /* + EnumHead, EnumEnd */ }
pub enum ElemKind { /* + Enum */ }

impl DecodeAction {
    /// 容器开始动作 → 序列元素形态（`NeedEnumHead => ElemKind::Enum` 等）。
    pub const fn elem_kind(self) -> Option<ElemKind>;
    /// 容器开始动作 → 「或显式 null」析取动作。
    pub const fn or_null(self) -> DecodeAction;
}
```

生成动作序列（与旧序列动作数相同）：

```
WriteEnumHead { has_payload }           // 包裹 + unit 策略的决策点
WriteVariantTag { tag, width, name }    // 标识（产品机按 identity 选 wire）
<payload 动作，既有不变>
WriteEnumEnd
```

解码对偶：

```
start() = NeedEnumHead
  → TokenEvent::EnumBegin { wrap }      // token 层吸收真实 wire
  → NeedVariantTag → VariantName / VariantTag
  → payload 动作（既有）
  → NeedEnumEnd → TokenEvent::EnumEnd
```

### 3.3 derive 生成物

- enum 自身：`start()` 换 `NeedEnumHead`；Start 发 `WriteEnumHead{has_payload}`、
  UnionEnd 发 `WriteEnumEnd`；payload 收尾的 `NeedSeqEnd` 换 `NeedEnumEnd`；
  decode Start 状态接受 `EnumBegin`、UnionEnd 接受 `EnumEnd`；状态枚举不增删；
- 父机：容器元素位用 `__child.start().elem_kind()`、`Option<用户类型>` 字段用
  `__child.start().or_null()`，其余转发/状态逻辑不改；
- JSON 产品机适配新动作，wire 保持 `array2 + name + null` 不变。

### 3.4 `mp_denco`：单一三维配置

```rust
pub enum MpEnumWrap { Array2, Map1, Bare, Auto }
pub enum MpEnumIdentity { Tagged, Name, IndexMin, Auto }
pub enum MpUnitPayload { Null, EmptyArray, EmptyMap, Bare }

pub struct MpEnumRepr {
    pub wrap: MpEnumWrap,
    pub identity: MpEnumIdentity,
    pub unit: MpUnitPayload,
}
impl MpEnumRepr {
    pub const fn tagged() -> Self;        // {Array2, Tagged, Null}：默认 wire
    pub const fn name_array() -> Self;    // 既有 NameArray preset
    pub const fn index_min() -> Self;     // 既有 IndexMin preset
    pub const fn name_map() -> Self;      // {Map1, Name, Null}
    pub const fn external_name() -> Self; // rmp H：{Map1, Name, Bare}
    pub const fn auto() -> Self;          // {Auto, Auto, Null}（仅解码）
}

pub struct MpFormatConfig {
    pub layout: MpStructLayout,
    pub message: MessageConfig,
    pub enum_repr: MpEnumRepr, // 替代本轮临时加的 `variant: MpVariantRepr`
}
```

- `MpVariantRepr::{Tagged, NameArray, IndexMin}` 保留为兼容 preset，
  `with_variant_repr` 内部映射到 `MpEnumRepr`；`array_compat()`/`map_name_compat()`
  语义不变（映射到 `name_array()`）；
- **Auto 只允许解码**：编码侧遇到 `Auto` 报专用错误（新增公开
  `MpEncodeKind::UnsupportedEnumAuto`），禁止静默退化。

### 3.5 Auto 运行时识别规则

| 位置 | 首字节 | 规则 |
| --- | --- | --- |
| enum 头 | array 头（`0x90–0x9f/0xdc/0xdd`） | `wrap=Array2`，头 count 必须 =2 |
| enum 头 | map 头（`0x80–0x8f/0xde/0xdf`） | `wrap=Map1`，头 count 必须 =1 |
| enum 头 | str 头（`0xa0–0xbf/0xd9–0xdb`） | `wrap=Bare`，随后读 `VariantName` |
| enum 头 | 非负整数头（`0x00–0x7f/0xcc–0xcf`） | `wrap=Bare`，随后读任意宽度整数 |
| 标识 | str / int | `Name` / 整数（`Tagged` 与 `IndexMin` 共用任意宽度路径） |
| unit payload | `nil`/`[]`/`{}` | wrapped unit 的合法 payload（只校验空形状，与 `unit` pin 无关；非空容器报 `InvalidTag`） |
| unit payload | 裸形状 | 不消费字节，token 层合成 `Value{Unit,Null}` |

- 轴可 pin（`Array2`/`Map1`/`Bare`、`Name`/`Tagged`/`IndexMin`）以排除其它表示；
  被排除的 enum 头/标识报 `Token(InvalidTag)`；
- unit 形状**不做严格 pin**（解码宽容）：`unit` 轴只影响编码，wrapped unit 的
  解码接受 `nil`/`[]`/`{}` 三者，与 pin 的取值无关；`unit = Bare` 时解码还接受
  裸标识头，payload 类型为 unit 的 variant 可从裸标识合成 payload。实现理由：
  各语言对 unit 的 wire 表达不统一，宽容读是跨语言兼容路径（JSON 侧只接受
  `null`，见 `2026-12-05-enum-quality-and-tooling.md` §B1）；
- `Bare` 包裹的 payload variant 非自定界：仅适合 denco 自身或按 schema 两段读的
  对端；不进默认、不进 Auto 的 payload 变体场景（unit 裸标识可 Auto）。它也是
  「标识 + payload」两个 MP 值，因此父 struct 配置 `UnknownPolicy::Skip` /
  `DuplicatePolicy::{First,Last}` 时不能安全跳读（`SkipValue` 只跳一个值）。

## 4. 支持矩阵与实测证据

spike（独立 worktree，未入库）实测：

| wrap \ identity | Name | IndexMin | Tagged | Auto（解码） |
| --- | --- | --- | --- | --- |
| `Array2` | ✅ | ✅ | ✅（默认） | ✅ |
| `Map1` | ✅ | ✅ | ✅ | ✅ |
| `Bare` | ✅（流式） | ✅（流式） | ✅（流式） | ✅ |
| unit `Null`/`[]`/`{}` | ✅ | ✅ | ✅ | ✅ |
| unit `Bare`（脱出包裹） | ✅ H | ✅ | ✅ | ✅ |

- 2×2×unit 精确 wire + 往返 + 1 字节窗口全部实测；
- **rmp-serde 1.3.1 H 零配置双向逐字节一致**：`{Map1, Name, Bare}` + Array 布局 ==
  `rmp_serde::to_vec`，+ MapName 布局 == `to_vec_named`，unit/newtype/tuple/struct
  四形态；rmp 解 denco 输出、denco Auto 解 rmp 输出均通过。这同时修正了
  `.tmp/mp-compat-research/code-impact.md`/旧设计里「rmp payload 总被数组包裹」的
  说法（实测 `{"Scalar": 42}` 不包数组）；
- 嵌套：struct 字段内嵌 enum、`Vec<enum>`、`Option<enum>`、`Vec<Option<enum>>`、
  enum-in-enum、两层嵌套、1 字节窗口、同步/异步全部通过；
- 既有测试零回归：spike worktree `cargo test --offline --workspace` **28 target /
  304 通过**；JSON/derive 既有测试一行未改，默认 MP `Tagged` wire 不变；唯一机械
  改动是 `crates/mp_denco/tests/message_api_.rs` 手写协议机补 2 条 ack arm。
- 代价：生产代码 `+953/-167`（纯逻辑约 680 行）；MP 解码产品机 +328 为主要成本，
  新增 2 个私有状态字段 + 1 个 `ContainerFrame` 变体；derive 生成器净 -73 行。
  证据与实验 patch 见 `.tmp/enum-orthogonal/`（临时目录，不入库）。
- **正式实现验证（阶段 1+2）**：workspace `28 target / 310 passed`（JSON/derive
  既有测试零改动）；`mp_denco --features serde-interop` 全绿（含
  `rmp_h_zero_config_interop_`：`{Map1, Name, Bare}` + Array 布局与
  `rmp_serde::to_vec`、+ MapName 与 `to_vec_named` 的四形态**逐字节一致**，
  双向解码通过）；Auto 解 NameArray/IndexMin/Tagged/NameMap/IndexMap/H，被 pin
  排除的格式报 `Token(InvalidTag)`；24 组合（Array2/Map1 × Name/IndexMin/Tagged
  × unit 四形状）精确 wire + 整块/1 字节往返；默认 `Tagged` wire 逐字节不变；
  Auto 编码报 `MpEncodeKind::UnsupportedEnumAuto`（写 0 字节）。

## 5. 兼容性与 breaking 面（用户已确认）

- `abs_denco` 5 个封闭公共枚举共新增 10 个变体 + 1 个新枚举（`EnumWrap`）+
  2 个 const helper = **breaking**（0.x 接受；外部手写产品机/协议机需补 match，
  仓库内仅 1 个测试文件补 2 条 arm）；
- `MpFormatConfig` 的 `variant` 字段改为 `enum_repr`（本轮 B 阶段刚引入、未发布，
  直接替换；结构体字面量构造者仍受影响，0.x 接受）；`with_variant_repr` /
  `array_compat` / `map_name_compat` 保留为兼容 preset；
- 默认 wire 全部不变；`MpVariantRepr` 三态保留为 preset；
- `MpEncodeKind` 新增 `UnsupportedEnumAuto`（additive）。

## 6. 实施阶段

1. **阶段 1（默认 wire 不变的重构）——已完成 `d9d46f1`**：`abs_denco` union 级
   原语 + `EnumWrap` + helper；derive enum 生成物重构；JSON 产品机适配；MP 产品机
   在既有 `Tagged`/`NameArray`/`IndexMin`（均 Array2）下适配；全量测试全绿、默认
   wire 逐字节不变。
2. **阶段 2（配置与全表示）——已完成 `4593c2e`**：`MpEnumRepr` 三维配置（单字段
   `enum_repr` 取代阶段 1 临时的 `variant`）+ `Map1`/`Bare`/`Auto` 实现 + unit 四
   形状 + `MpVariantRepr` preset 映射 + Auto 编码报错
   （`MpEncodeKind::UnsupportedEnumAuto`）+ rmp H preset 与互操作测试 +
   `crates/mp_denco/tests/enum_orthogonal_.rs`（12 用例）；JSON 行为不变。
3. **阶段 3（文档与收尾）——本文档会话内完成**：回填 §4 实测/实现结论、更新
   `2026-12-05-mp-no-tag-compat.md`、`2026-12-05-cross-language-json-msgpack-interop.md`
   推荐配置与 `2026-12-05-next-session-p3-5-mp-namemap.md` 交接；全量验收。

## 7. 后果与开放问题

**正面**：一个抽象覆盖全部候选（含此前判定需 breaking/黑魔法的 NameMap/H）；
derive 与 JSON 状态机复杂度不增；rmp-serde 零配置双向成为现实；Auto 让读旧数据/
对端数据不再依赖事先约定。

**开放问题**（2026-12-05 质量收口轮已逐条决定，因果见
`2026-12-05-enum-quality-and-tooling.md`）：

1. 是否把 `WriteVariantTag` 合并进 `WriteEnumHead`？**决定：不做**。收益只是
   少一次动作，破坏面覆盖封闭公共枚举、derive 生成物与 2 个产品机，且无基准
   证明收益（若未来基准显示 enum 编码占比显著，再按 AGENTS#1 请用户拍板）；
2. 解码侧 unit 形状是否要严格配置？**决定：不做**。unit 三形状语义等价、宽容
   读是跨语言兼容所需；真 pin 要给 `MpEnumRepr` 加公开字段（breaking，需用户
   拍板），仅在出现「协议要求 unit 形状必须与 schema 一致」的实际案例时再设计；
3. 是否为 H 提供开箱整体 preset（如 `MpFormatConfig::rmp_default()`）？**决定：
   不做**。单个 preset 无法同时覆盖 `to_vec`(Array) 与 `to_vec_named`(MapName)
   两种对端布局，且公开 API 不宜嵌第三方库语义；文档给两行配置组合即可；
4. JSON 是否也暴露 enum 表示配置？**决定：不做**（本轮）。保持 JSON 恒为
   `["V", payload]` + unit `null`，与 MP `NameArray` 同构是跨格式一致性基础；
   若用户明确要求与 serde_json 的 externally tagged（JSON 版 H）零配置互操作，
   再按独立 `JsonEnumRepr` 设计（`JsonFormatConfig` 加字段属 breaking）；
5. `Auto` 的常用「部分 pin」组合是否需要语法糖 preset？**决定：不做**。公开
   字段的结构体字面量已可表达（如 `{wrap: Array2, identity: Auto, unit: Null}`
   仅解码），`with_enum_repr` 的 rustdoc 已给示例；preset 只省一行、徒增 API
   面。
