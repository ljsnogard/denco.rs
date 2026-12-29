# MessagePack「不依赖 MP Tag」的 variant 表示：候选方案与拍板

> **当前结论（草稿，待用户拍板）**：MP 的 enum variant 目前是固定宽度 FNV tag
> 的 2 元数组，属于 denco 私有布局。经源码核对，derive 生成物**已经同时**支持
> `TokenEvent::VariantTag`（MP）与 `TokenEvent::VariantName`（JSON），
> `WriteVariantTag` 也**已经携带 variant 名**；因此「名字型 variant」可以在
> **不改 `abs_denco` 原语、不改 derive 生成物**的前提下，仅由 MP 产品机按配置
> 切换出来。推荐以 **opt-in** 方式新增独立的 `MpVariantRepr` 配置（默认保持
> 现状），首批实现 `NameArray`（`["Variant", payload]`，unit 用 `nil`）与
> `IndexMin`（最小宽度整数索引），`NameMap`（rmp-serde 风格 `{"Variant": payload}`）
> 因编码侧需要额外的动作区分/前瞻，列为后续可选。

> **2026-12-05 后续更新（重要）**：本文 §5.2/§6/§7 中「NameMap/H 留后续独立设计、
> 需要 breaking 或产品机延迟写头」的结论已被
> [`2026-12-05-mp-enum-orthogonal.md`](2026-12-05-mp-enum-orthogonal.md) 取代：
> spike 实测表明把 enum 外层表示抽象成 union 级原语（`EnumHead`/`EnumEnd`）后，
> 全部候选可表达为三维正交配置（包裹 × 标识 × unit），父机不感知 wire，且
> **rmp-serde H 可零配置双向逐字节一致**。用户已拍板按正交化方案分阶段落地。

## 1. 背景与目标

- 跨语言实测（`2026-12-05-cross-language-json-msgpack-interop.md` §9）确认：
  MP 的 struct 布局中 `Array`/`MapName` 本身不依赖 MP Tag，在「enum 改成整数字段、
  bytes=bin、`OptionRepr::Null`」下可与 msgpack-cxx / rmp-serde / Go / C# 等
  逐字节一致；唯一过重依赖 MP Tag 的是 **enum variant 的表示**（固定宽度
  u16/u32 整数 tag，值默认 `FNV-1a32(variant_name)`）与 `MapTag` 默认布局。
- 目标：为 MP 提供**至少一种**不依赖 MP Tag 的 variant 编码/解码方式，使
  「struct + 标量 + Vec + Option + 自由 map + bytes + enum」的简单模型能与主流
  MP 库双向语义互解；`MapTag` 继续作为 denco 私有原生布局保留。
- 约束：公共 API 变更须用户确认（AGENTS.md #1）；0.x 可以 breaking，但优先
  opt-in 以免大范围返工。

## 2. 现状事实（只读核对，文件:行号为当前 HEAD `87c7849`）

### 2.1 wire 基线

- struct 布局由 `MpFormatConfig.layout` 选择：`MapTag`（默认，固定宽度整数 key）/
  `MapName`（str key）/ `Array`（位置）。
  （`crates/mp_denco/src/message/config_.rs:14-21,49-62`）
- enum 恒为 2 元数组：`[variant_tag, payload]`；`variant_tag` 是**固定宽度**
  整数（默认 u16，`#[denco(tag_width)]` 控制），值默认
  `FNV-1a32(variant_name) & mask`，可用 `#[denco(tag = N)]` 覆盖。
  （`crates/mp_denco/src/message/encode_.rs:355-362`、`crates/denco_macro/src/encode_.rs:2633-2645`）
- JSON enum 是 2 元数组 `["VariantName", payload]`，unit payload 为 `null`。
  （`crates/json_denco/src/message/encode_.rs` 的 `WriteVariantTag` 分支与
  `crates/denco_macro/src/encode_.rs` 的 `WriteValue{Unit, Null}`）

### 2.2 原语与 derive 的现成能力（关键）

- `EncodeAction::WriteVariantTag { tag, width, name }` **同时**携带整数 tag 与
  variant 名（`crates/abs_denco/src/message/primitives_.rs:438-451`）；MP 产品机当前只使用
  `tag`/`width` 并注释「`name` 供 JSON 等文本格式使用」
  （`crates/mp_denco/src/message/encode_.rs:355-356`）。
- `DecodeAction::NeedVariantTag { tag_width }` 是 parser 请求「读 variant 标识」的
  动作（`crates/abs_denco/src/message/primitives_.rs:309-314`）；产品机负责把它翻译成
  具体 wire 读取并发出 `TokenEvent`。JSON 产品机在该动作下读 str 并发
  `TokenEvent::VariantName(&str)`，MP 产品机读固定宽度整数并发
  `TokenEvent::VariantTag(u32)`。
- derive 生成的 enum parser **同时**匹配两种事件：
  `(Variant, TokenEvent::VariantName(name))` 与
  `(Variant, TokenEvent::VariantTag(tag))`
  （`crates/denco_macro/src/decode_.rs:4650-4682`）；encoder 生成
  `SeqBegin{count:2}` → `WriteVariantTag{tag,width,name}` → payload → `SeqEnd`
  （`crates/denco_macro/src/encode_.rs:3613-3614,2638-2645`）。
- MP 产品机的编码/解码状态都持有完整 `&MpFormatConfig`
  （`crates/mp_denco/src/message/encode_.rs:425-429`、`decode_.rs:591`），足以按新配置
  切换 variant 表示。
- `TAG_WIDTH` 是机器 trait 常量，derive 已按属性生成
  （`crates/denco_macro/src/decode_.rs:1781` 等）；它只是「固定宽度整数 tag/字段 key」的
  宽度声明，名字型表示下可以忽略。

**推论**：名字型 variant 的编码只需在 MP 产品机的 `WriteVariantTag` 分支写 MP
`str`（而非固定宽度 uint），解码只需在 `NeedVariantTag` 分支读 MP `str` 并发
`VariantName`。这与 JSON 产品机的既有做法同构，**不需要扩展 `abs_denco` 的封闭
公共枚举，也不需要改 derive 生成物**。

### 2.3 最小宽度整数索引

`NeedVariantTag`/`WriteVariantTag` 的「固定宽度」语义只由产品机解释；在新增的
`IndexMin` 模式下，产品机可改为「按 MP 规范读写最小编码整数」，事件仍是
`VariantTag(u32)`/`WriteVariantTag{tag}`。`#[denco(tag = N)]` 可直接复用为显式
索引映射。改动同样只落在 MP 产品机。

## 3. 候选方案

记 payload 形状：unit、newtype 标量/struct、tuple、struct variant（payload 容器
由 derive 生成，产品机只透传）。

### 3.1 A. `NameArray`：`["Variant", payload]`（unit 用 `nil`）

- wire 与 denco JSON enum 同构，只是把 JSON 文本换 MP 类型。
- 改动：MP 产品机 `WriteVariantTag` 写 str；`NeedVariantTag` 读 str 发
  `VariantName`。**无需改原语/derive**（见 §2.2）。
- 对端：所有主流库默认都能读 array/str/nil；语义解析需对端手写「数组首元素取
  variant 名，第二元素取 payload」。Rust 侧可用 serde 元组
  `(String, Payload)` 适配，rmp-serde 能直接编解码该元组（待 B2 实测）。
- 风险：不是任何库的**原生 enum** 表示（rmp-serde 原生是
  `{"Variant": payload}`；C# union 是 `[tag, object]`），但「语义互解」成本最低、
  与 JSON 心智模型一致。

### 3.2 B. `NameMap`：`{"Variant": payload}`（rmp-serde enum 默认形状）

- 编码侧难点：derive 当前先发 `WriteSeqBegin{count:2}` 再发 `WriteVariantTag`，
  产品机在看到 `WriteSeqBegin` 时**无法知道**这个序列是 enum 还是普通 Vec/元组，
  不能直接改写 map 头。可选做法：
  - 给 `EncodeAction` 增加 enum 专用 begin/end 动作（**修改封闭公共枚举 = breaking**），
    derive 随之改动；
  - 或产品机在 `WriteSeqBegin` 后做一次动作前瞻/延迟写头：若下一动作是
    `WriteVariantTag` 则写 map 头、否则写 array 头（状态机变复杂，但不动公开 API）。
- 解码侧：`NeedSeqBegin` 时 peek map 头并发合成 `SeqBegin{count:2}`、读 key 发
  `VariantName`、`NeedSeqEnd` 时按 map 结账；可只改 MP 产品机。
- 收益：与 rmp-serde 的 enum 默认表示**可能逐字节一致**（取决于 unit variant 与
  newtype payload 的具体形状，由 B2 实测确认）。
- 代价：编码侧复杂度最高；unit variant 是否直接写 `"Variant"`（无 payload）会与
  derive 现有「unit payload 写 `WriteValue{Unit,Null}`」冲突，需要额外约定。

### 3.3 C. `IndexMin`：`[最小宽度整数索引, payload]`

- 复用固定宽度 tag 的 2 元数组结构，只把整数改成最小编码；`#[denco(tag = N)]`
  作为显式索引。
- 改动：仅 MP 产品机读写整数的方式；默认索引仍需用户显式映射（当前默认 FNV
  不适合作为跨端索引）。
- 对端：C++/Go/Java/TS 通常把 enum 当整数处理，手写解析成本低；C#
  MessagePack-CSharp 的 `[Union]` 默认是 `[key, object]`（key 类型待实测），
  有可能接近甚至逐字节一致。

### 3.4 D. unit variant 直接写字符串

单独无法与「2 元数组 + payload」共存（derive 固定按 2 元数组生成）；若只在 unit
variant 上特殊化，则同一 enum 内表示不统一，解析方需要靠 wire 形状分派，歧义大。
建议不单独采用，最多作为 `NameMap` 模式下 unit 的附带约定。

### 3.5 默认表示是否改变

- **保持默认 `Tagged`（现状）**：不破坏现有 52 个 derive 用例、大量手写机测试
  与 `#[denco(tag)]`/`tag_width` 语义；新增配置以 opt-in 暴露。风险最低。
- **改默认**：MP 默认布局改 `Array`/`MapName`、variant 默认 `NameArray`/`IndexMin`，
  `MapTag` 降为显式 opt-in。0.x 可接受，但需要成批改测试/文档/示例，且与
  「`MapTag` 是 denco 私有原生布局」的既有宣称产生取舍。

## 4. 公开 API 变更清单（2026-12-05 已拍板，见 §6）

拟新增（均为 **additive**，不改既有签名）：

- `mp_denco::message::MpVariantRepr`（新公开枚举，非 `non_exhaustive`，与既有风格
  一致）：`Tagged`（默认）/ `NameArray` / `IndexMin`（首批）；`NameMap` 视拍板。
- `MpFormatConfig` 增加公开字段 `variant: MpVariantRepr`（结构体字面量构造的用户
  需补字段；仓库内均走 `new`/构造器，0.x 可接受）。
- `MpFormatConfig::with_variant_repr(self, ...) -> Self`（const）。
- 兼容 preset 构造器（命名待定），例如：
  - `MpFormatConfig::array_compat()`：`Array` + `Null` + `NameArray`（对应 rmp
    `to_vec` / msgpack-cxx `MSGPACK_DEFINE` / C# `[Key(int)]` / Go array）；
  - `MpFormatConfig::map_name_compat()`：`MapName` + `Null` + `NameArray`（对应
    rmp `to_vec_named` / msgpack-cxx `MSGPACK_DEFINE_MAP` / Go 默认 / C# map /
    TS object）；
  - 是否另加 `variant_*` 单独的构造器取决于拍板。
- 解码采用**显式配置、不自动探测**（tag/name/index 并存自动探测有歧义风险）。

## 5. 跨语言实测证据（2026-12-05，六语言）

> 完整报告：`denco/.tmp/mp-compat-research/interop-report.md`（临时目录，不入库；
> 含 35 条 canonical hex、六语言最小工程、`run-all.sh` 复现脚本）。模型为
> `struct Point{x,y}` + `enum Shape{Unit, Scalar(u32), Point(Point), Bytes(Vec<u8>)}`。

候选族（报告 §2.2）：C1 `["V", payload]`（= 本设计的 `NameArray`）、C2
`{"V": payload}`、C3 裸最小整数 + payload、C3b `[最小整数, payload]`（= 本设计的
`IndexMin`）、C4 unit 裸字符串、H = C2+C4（rmp-serde enum 默认形状）。

### 5.1 关键实测结论

1. **通用可产生/可消费不是区分点**：六语言用通用 API 对全部 35 条 canonical
   样本都能逐字节产生（35/35），默认 `unpack/decode/Unmarshal/Deserialize<object>`
   也都能消费成通用对象（C3 裸 tag 复合样本需流式两段读）。
2. **差异在「typed 默认」与 rmp-serde 双向**：
   - **H 是唯一在某种语言里「默认产生 + 默认消费」都成立的候选**：rmp-serde 1.3.1
     的 enum 默认 wire 就是 H（unit→`"V"` 字符串，带 payload→`{"V": payload}`，
     与 `to_vec`/`to_vec_named` 无关，仅 payload 内 struct 布局不同；5/5 双向）。
   - **C2 `{"V": payload}` 最容易被六语言默认读成 map/对象**（但无库 typed 默认写
     纯 C2，unit 形态各库不统一）。
   - **C1 `["V", payload]` 与 C3b `[int, payload]` 在 typed 层没有任何库默认支持**
     （rmp-serde 报 `invalid type: sequence, expected variant identifier`；
     C# `[Union]` 只接受 `[int, []]`/其自身 payload 约定，不接受 `[0, nil]`）。
   - **C3（裸整数 tag，无外层数组）**：C#/Go/C++ 的 enum typed 默认能直接读整数，
     Rust rmp-serde 仅 unit variant 可；但复合样本不是自定界单对象，对端必须按 schema
     两段读——与 denco「2 元数组 + payload」形状不同。
3. **整数宽度**：六语言默认最小编码一致（fixint/uint8/uint16/uint32；Go `int64`
   需 `UseCompactInts(true)`），`IndexMin` 的整数部分可逐字节对齐；索引值必须显式
   `#[denco(tag = N)]`（denco 默认 FNV 不是 0..N）。
4. **rmp-serde 的 enum payload 形状**（2026-12-05 spike 修正）：`rmp-serde` 1.3.1
   的 newtype/tuple/struct variant 写单 entry map（如 `{"Scalar": 42}`），newtype
   标量 payload **不**再包一层数组；unit variant 写裸字符串 `"V"`。因此 H
   （`{wrap=Map1, identity=Name, unit=Bare}`）可与 denco 逐字节一致（spike 已实测），
   原「payload 总被数组包裹、无法一致」的说法不成立。
5. **bytes**：rmp-serde 默认把 `Vec<u8>` 写成 u8 数组，需 `serde_bytes` 才是 bin；
   C++/Go/C#/Java/TS 需各自显式 bin API。denco MP bytes=bin 的目标不变，对端需配置。
6. 其他风险见报告 §8：unit 形态歧义（各库 `"V"`/`nil`/`[]`/裸整数不同）、payload
   struct 的 array/map 布局必须与 denco `MpStructLayout` 对齐、Go map 顺序不确定、
   C# `[Union]` 需显式属性且 payload 形状受限。

### 5.2 对本设计的影响

- 本设计首批 `NameArray`/`IndexMin` 属于「六语言通用 API 可逐字节产生 + 可通用消费」
  的候选，满足「语义互解」验收（对端需手写 array 首元素分派）；与 JSON 同构的
  `NameArray` 还能让对端一套适配同时服务 JSON/MP。
- **若要 rmp-serde 零配置双向，需要 H（C2+C4）**，即 `NameMap` + unit 字符串；
  **2026-12-05 更新**：该形状已由
  [`2026-12-05-mp-enum-orthogonal.md`](2026-12-05-mp-enum-orthogonal.md) 的正交化
  方案覆盖（`{wrap=Map1, identity=Name, unit=Bare}`，spike 实测零配置双向逐字节
  一致），不再需要「后续独立设计」。
- 索引型 `IndexMin` 的 typed 互通仅 C# `[Union]` 部分成立（unit 需 `[]` 且 payload 受限），
  因此文档定位为「整数 enum / 手写 schema 分派」场景，而非开箱即用。

## 6. 决策记录（2026-12-05，用户拍板）

**已确认**：

1. 采用 **opt-in** 新增独立 `MpVariantRepr` 配置，**默认保持 `Tagged`**（既有 wire 不变，
   `MapTag` 继续作为 denco 私有原生布局）；不修改 `abs_denco` 的封闭公共枚举，也不改
   derive 生成物。
2. 首批实现两种表示：**`NameArray`**（`["Variant", payload]`，unit 用 `nil`，与 JSON
   同构）与 **`IndexMin`**（`[最小宽度整数索引, payload]`，索引值用 `#[denco(tag = N)]`
   显式给出；未显式给出时仍是 FNV 值、仅适用于 denco 自身）。
3. 新增公开 API（additive）：`MpVariantRepr` 枚举、`MpFormatConfig.variant` 字段、
   `with_variant_repr`、兼容 preset `array_compat()` / `map_name_compat()`；`new()`
   保持原签名（内部默认 `Tagged`）。**2026-12-05 更新**：正交化阶段 2（`4593c2e`）
   已把 `MpFormatConfig.variant` 合并为单一 `enum_repr: MpEnumRepr` 三维配置；
   `MpVariantRepr`/`with_variant_repr`/`array_compat`/`map_name_compat` 保留为
   兼容 preset（见 `2026-12-05-mp-enum-orthogonal.md`）。
4. `NameMap`（rmp-serde 风格 `{"Variant": payload}`）在本文拍板时**本轮不做**；
   **2026-12-05 更新**：后续 spike 证明可通过 union 级原语 + 正交配置实现（含 H
   零配置双向），归属 `2026-12-05-mp-enum-orthogonal.md` 阶段 2。
5. 解码在本文拍板时采用显式配置、不做自动探测；**2026-12-05 更新**：正交化 spike
   已验证「首字节运行时识别（Auto）」可行且无字节级歧义，纳入了新设计（仅解码
   启用，编码显式报错）。
6. 跨语言验收：`NameArray` 与各语言的「语义互解」（对端手写 array+str 分派）；
   `IndexMin` 与「整数 enum / C# Union 形状」的兼容性以 B2 实测结论为准。

**不采纳**：直接改 MP 默认布局/表示（breaking、约 44 个 mp 字节断言 + 7 个 derive
精确 wire 用例需重算）；unit variant 裸字符串（需 union 外层形状按 variant 分叉，
歧义且与 JSON 不同构）。

## 7. 实施状态与后果

**已落地（提交 `d0e3cb2`）**：

1. 配置层：`MpVariantRepr{Tagged, NameArray, IndexMin}` + `MpFormatConfig.variant`
   字段（`new()` 签名不变、默认 `Tagged`）+ `with_variant_repr` +
   `array_compat()` / `map_name_compat()`；`with_option_repr` 不再重置 variant；
   **2026-12-05 后续**：已被 `MpEnumRepr` 三维配置取代（字段名 `enum_repr`），
   上述类型/方法作为兼容 preset 保留（见 `2026-12-05-mp-enum-orthogonal.md`）；
2. MP 产品机：编码 `WriteVariantTag` 三分支（定宽 tag / MP str / 最小整数）；
   解码 `NeedVariantTag` 三分支（`TagDec` / `StrDecoder`+`VariantName` /
   `LeafDecoder`+`VariantTag`），新增私有 `NameTarget` 区分字段名与 variant 名；
3. 测试：`crates/mp_denco/tests/variant_repr_.rs` 8 用例（四 variant 形态 × 两表示 ×
   Array/MapName、1 字节窗口、sync/async、默认 wire 不变、错误路径）；
   `crates/mp_denco/tests/serde_interop_.rs` 新增 3 个条件用例，实测 `NameArray` 的
   enum wire 与 rmp 元组 `(String, payload)` **逐字节一致**、`map_name_compat`
   与 `rmp to_vec_named` 元组逐字节一致、`IndexMin` 与 `(index, payload)` 元组
   逐字节一致（语义互解的最低成本路径有实测证据）；
4. 默认表示与 `MapTag` 定位保持不变（0 返工：既有 mp/derive 测试一行未改）。

**后续（不在本轮）**：

- `NameMap` / H（`unit→"V"`、payload→`{"V": payload}`）与解码自动探测：**已升级
  为** `2026-12-05-mp-enum-orthogonal.md` 的正交化设计（用户拍板分阶段落地），
  不再是本文的后续项；
- 与主流库的 typed union 互操作：C# `[Union]` 只接受 `[int, []]`/自身 payload
  约定，`IndexMin` 的 unit 是 `[0, nil]`，需要文档说明或对端手写。
