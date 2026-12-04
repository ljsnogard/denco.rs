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

- `SampleParser`：真实状态 enum（Start/Fields/各字段值/Tags|Blobs 的 Begin/Elem/End/
  Done），字段级 Vec 用「count + left 计数」收齐；`fields_left_` 记录 struct 剩余字段。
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
3. **`NeedField` 同时接受 key 与 end（设计 v1 约定）在 MP 上落地**：token 层在
   当前 struct frame 的 `entries == count` 时用 `NeedField` 合成 `StructEnd`；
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

## 未覆盖

- P2 enum（`VariantTag` / `[variant_tag, payload]` / 子机组合）；
- P3 嵌套用户类型 + mixed TagWidth（父机拦截子机 `Done` 后 `finish()` 的完整链路）；
- JSON enum（variant 名字符串 key）的原语形态；
- 显式 tag、tag 碰撞多 variant 的产品机路径；未知字段 Skip / duplicate First/Last。
