# A 风格 parser/generator 的真实字节层探针（P1）结果

探针：`probes/pg_probe/`（源码先在 `.tmp/derive_probe/pg_probe/` 迭代；独立 crate，
`cargo run --offline` 直接跑）。基线是 `probes/nested_probe/` 的 MP token 层、
1 字节窗口与同步/异步 driver；本探针替换其 message 层。

## 目的

验证「每类型一个状态机 + 静态子机组合」（方案 A）在**真实 MP 字节层**上可行：

- 复合层不再预生成 `Vec<EncodeAction>` 动作计划，而是真实 cursor/状态机；
- 产品机泛型化，token 层与 driver 不感知具体 parser/generator 类型；
- 1 字节窗口下同步与真实异步共用同一产品机类型。

## 类型与结构

```rust
struct Sample {                 // TAG_WIDTH = u16，MP MapTag
    id: u64,
    title: String<Global>,
    payload: Vec<u8>,           // bin leaf
    tags: Vec<String<Global>>,  // 字段级 seq<str>
    blobs: Vec<Vec<u8>>,        // 字段级 seq<bin>
}
```

- `SampleParser`：真实状态 enum（Start/Fields/各字段值/Tags|Blobs 的 Begin/Elem/
  Done）；struct 用 `fields_left_` 记录剩余字段，字段级 Vec 见下文 P5。
- `SampleGen<'v>`：真实 cursor（字段下标 + 元素下标），ack 推进；字段级 Vec 发
  `WriteFieldBegin -> WriteSeqBegin -> WriteValue* -> WriteSeqEnd -> WriteFieldEnd`。
- 产品机泛型化：

```rust
struct MpMessageDecoder<'a, P: TrMessageDecoder> { parser_: &'a mut P, state_: &'a mut DecodeState, action_: DecodeAction }
struct MpMessageEncoder<'a, 'v, G: TrMessageEncoder<'v>> { generator_: &'a mut G, state_: &'a mut EncodeState<'v> }
```

`SampleDecoder` / `SampleEncoder` 只负责「持有具体机器 + 实现 `TrDecoder/TrEncoder<Sample>`」。

## 通过项（`cargo run --offline`，0 失败）

- 6 个样本：普通值、`tags` 空、`blobs` 空、`blobs` 含空 bin、多元素、
  **16 元素（多字节容器头回归）**；
- 每个样本：同步编码 → 1 字节 `BufReader` 同步解码 == 输入；真实异步 `abs_buff`
  编码字节 == 同步编码字节；1 字节 demand 异步解码 == 同步输出；
- wire 形状：`Sample` 的 struct 头 `0x85` + 5 个字段 tag 按序；
- 1 字节窗口错误用例：未知字段 `UnknownField@4`、struct count 不匹配
  `CountMismatch@1`、重复字段 `DuplicateField@8`、截断走设备层 Contract、
  缺字段的 parser 事件级 `MissingField`。

## 关键发现

1. **无预生成计划可行**：cursor + 每 seq 的元素下标就足够推进包含字段级 Vec 的
   嵌套动作；ack 的数量由实际写出的字段/元素决定。
2. **产品机泛型化可行**：token 层/驱动只依赖 `TrMessageDecoder` /
   `TrMessageEncoder`，与 nested_probe 的硬编码相比没有协议层改动；这为 P2/P3
   的「父机持有子机」提供了宿主形状。
3. **`NeedFieldOrEnd` 同时接受 key 与 end（设计 v1 约定）在 MP 上落地**：token 层在
   当前 struct frame 的 `entries == count` 时用 `NeedFieldOrEnd` 合成 `StructEnd`；
   parser 不再构造 `NeedStructEnd`（原语保留，标 `#[allow(dead_code)]`）。
   这样 JSON token 层后续只需按首字节派发 key/`}`，parser 生成规则不变。
4. **修复继承自 nested_probe 的 1 字节窗口 bug**：多字节容器头
   （`array16/array32/map16/map32`，count > 15）原先在 `NeedStructBegin` /
   `NeedSeqBegin` 分支里**每次 feed 局部新建** `ContainerHeaderDec`，Progress 时
   已读的 header marker 丢失，下一 feed 从长度字节重新解析 → `InvalidTag`。
   修复：`DecodeState` 增加 `active_header_: Option<ContainerHeaderDec>`，跨 feed
   保存部分状态。回归样本 `tags = 16`、`blobs = 16`（编码 119 字节）在 1 字节
   窗口往返通过。
5. **MP 缺字段的字节级表现**：MP struct 结束由 count 决定，没有 end tag，
   因此「少写字段但 count 不变」表现为设备层 Contract/EOF；`MissingField` 只在
   parser 事件级可构造（防御分支），由事件级用例覆盖。

## P2：enum（已加入）

`Sample` 增加第 6 字段 `kind: Kind`；`Kind.TAG_WIDTH = u32`（与 `Sample` 的 u16
构成 mixed TagWidth，正向路径已覆盖）：

```rust
enum Kind {
    Unit,                                                      // [variant_tag, nil]
    Num(u64),                                                  // [variant_tag, u64]
    Text(String<Global>),                                      // [variant_tag, str]
    Pair(u64, String<Global>),                                 // [variant_tag, [u64, str]]
    Record { id: u64, name: String<Global>, flags: Vec<u8> },   // [variant_tag, {map(3)}]
}
```

- variant tag 用 FNV-1a32（u32 值域）+ salt rehash，与字段 tag 独立作用域；
  `Record` 的字段 tag 也用 u32。
- A 风格组合链路：`SampleParser` 在 `kind` 字段创建 `KindParser` 并转发事件，
  子机返回 `Done` 时拦截、`finish()` 取 `Kind`、回到 `after_value_()`；
  `SampleGen` 在 `WriteFieldBegin(kind)` 后创建 `KindGen` 并委托
  `next()/ack()`，子机 `Done` 后父机发 `WriteFieldEnd` 再推进 cursor。
- 8 个样本（5 种 variant + 16 元素多字节头回归 + 空 flags + 空串）1 字节
  sync/async 往返通过；wire 逐字节断言（`0x86`、`0x92`、`0xc0`、内层 `0x92`、
  `0x83`、`0xce`+4B）。
- 14 个错误用例通过：未知 variant `UnknownVariant@31`、union arity
  `CountMismatch@26`、Record 未知字段 `UnknownField@37`、Record 重复字段
  `DuplicateField@43`、variant tag 宽度错误 `InvalidTag@26`、payload kind
  错误（字节层 `InvalidTag` + 事件级 `WrongType`）等。
- 说明：`WrongType` 在字节层不可达——token 层按 parser 动作的 `TokenKind` 解码，
  字节不匹配会先报 `InvalidTag`；`WrongType` 由事件级用例覆盖。

## P3：嵌套用户类型 + mixed TagWidth（已加入）

新增 `Inner { code: u64, label: String }` 与 `InnerKind { A, B(u64) }`（均 u32），
`Kind` 追加 `Nested { inner: Inner }` 与 `Deep(InnerKind)`：

```text
Nested = [vtag_u32, { map(1){ inner_tag_u32: Inner } }]
Inner  = map(2){ code_tag_u32: u64, label_tag_u32: str }
Deep   = [vtag_u32, [ InnerKind union ]]          // enum-in-enum 两层 union
```

- **三层 Done 拦截链**：`InnerKindParser` Done → `KindParser` 收尾 union →
  `KindParser` Done → `SampleParser` 收 field，`Done` 从不传给产品机；
  generator 对称（`SampleGen` → `KindGen` → `InnerGen`/`InnerKindGen`）。
- **Nested 的收尾顺序**（MP 无 end tag 的必然结果）：`Inner` 子机 Done 后，
  `KindParser` 必须先返回 `NeedFieldOrEnd` 让 token 层用 count 合成 payload map(1) 的
  `StructEnd`，再返回 `NeedSeqEnd` 关 union；Deep 的 payload 是 union，
  Done 后直接 `NeedSeqEnd`。
- **mixed TagWidth 系统化负例**（错误在 tag marker 处即暴露）：
  - Sample 字段 tag 用 u32 marker（应 u16）→ `InvalidTag@1`；
  - Kind variant tag 用 u16 marker（应 u32）→ `InvalidTag@26`；
  - Inner 字段 tag 用 u16 marker → `InvalidTag@38`；
  - InnerKind variant tag 用 u16 marker → `InvalidTag@32`。
  正向路径：宽度由 parser/generator 的 `TAG_WIDTH` 关联 const 随动作/容器帧传递，
  token 层不持有全局宽度。
- 样本 8→11（新增 Nested label 空/非空、Deep A/B、16 元素回归），错误用例
  14→24（新增 4 个宽度错配 + 5 个深层 schema 错误 + 2 个事件级深层用例）全部通过；
  wire 逐字节断言覆盖 `0x86 / 0x92（Deep 两层）/ 0xc0 / 0x81 / 0x82 / 0x83 /
  各层 0xce+4B`。

## 未覆盖

- JSON enum（variant 名字符串 key）——下一阶段；
- 超过三层的嵌套（最小类型图已覆盖 Sample→Kind→Inner/InnerKind）；
- 显式 pin tag、tag 碰撞的多 variant 产品机路径；
- 未知字段 Skip / duplicate First/Last。
- P3 嵌套用户类型 + mixed TagWidth（父机拦截子机 `Done` 后 `finish()` 的完整链路）；
- JSON enum（variant 名字符串 key）的原语形态；
- 显式 tag、tag 碰撞多 variant 的产品机路径；未知字段 Skip / duplicate First/Last。

## P5：未知长度序列的析取动作 `NeedElemOrEnd`（已加入）

问题：状态机一次只能产出一个动作，而非自界定容器（JSON 数组、或未知长度的
`Vec`）在元素位置需要表达「下一个 token 是元素，或者容器结束」。解决方式与
`NeedFieldOrEnd`（key-or-end）同构：新增**命名析取动作**

```rust
// 未知长度序列的元素位置：元素或 SeqEnd；kind 是元素 leaf 的类型。
NeedElemOrEnd { kind: TokenKind }
```

- **MP**：token 层在 Seq 帧 `entries < count` 时按 `kind` 起叶子解码，否则弹帧
  发 `SeqEnd`。`SampleParser` 的 `tags`/`blobs` 不再记录 `tags_left_` /
  `blobs_left_`，也删除了 `TagsEnd`/`BlobsEnd` 状态；元素循环变成
  `Elem -> NeedElemOrEnd{kind} -> Value -> Elem -> ...`，长度完全由 token 层决定。
- **动作序列差异**（事件与 wire 字节不变）：

```text
改前：NeedFieldOrEnd → NeedSeqBegin → NeedValue×N → NeedSeqEnd → NeedFieldOrEnd
改后：NeedFieldOrEnd → NeedSeqBegin → NeedElemOrEnd×N → NeedFieldOrEnd
```

  改后少一个 `NeedSeqEnd` 动作：最后一个 `NeedElemOrEnd` 由 token 层消费并从
  count 合成 `SeqEnd` 事件。11 个样本的编码字节数、wire 断言、24 个错误用例
  全部保持通过。
- **边界**：`kind` 只能表达 leaf 元素（u64/str/[u8]）；`Vec<用户类型>` 需要另行
  扩展（token 层按容器帧与语法派发子机，而不是由 parser 给 kind）。
- **count 形状统一为 `Option<usize>`**：MP 产品机发 `StructBegin/SeqBegin {
  count: Some(n) }`，JSON 发 `None`；parser 对 `None` 不依赖 count（JSON 场景由
  seen-set/`NeedElemOrEnd` 处理）。这是公共原语的定稿形状。
