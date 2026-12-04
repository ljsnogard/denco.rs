# JSON enum 探针结果（P4）

探针：`probes/json_enum_probe/`（源码先在 `.tmp/derive_probe/json_enum_probe/`
迭代；独立 crate，`cargo run --offline`）。JSON 叶子 codec 复用 `json_denco`。

## 目的

验证「variant 名字符串 key」的 JSON enum 可行性，并落实两个已确认的设计决策：

1. **JSON enum wire 用统一 2 元数组**：`["VariantName", payload]`，与 MP 的
   `[variant_tag, payload]` 同构；
2. **原语：解码事件二分 + 编码动作携带 tag+name**：
   - `TokenEvent::VariantName(&str)` 与 `VariantTag(u32)` 并列，parser 同时接受；
   - `EncodeAction::WriteVariantTag { tag, width, name }`，token 层按格式选用。

## 类型与 wire

```rust
struct J { id: u64, kind: Kind }     // JSON 对象；字段 key 用字符串名
enum Kind {
    Unit,                                       // ["Unit", null]
    Num(u64),                                   // ["Num", 42]
    Text(String<Global>),                       // ["Text", "hi"]
    Pair(u64, String<Global>),                  // ["Pair", [7, "x"]]
    Record { code: u64, name: String<Global> }, // ["Record", {"code": 9, "name": "n"}]
}
```

- 字段 key 用 JSON 字符串名（MapName layout）；`FieldRef` 仍带 tag，但 JSON
  token 层只用 `name`。`TAG_WIDTH` 对 JSON 不参与 wire。
- 解码：JSON token 层把 variant 名解析成 `VariantName`；`KindParser` 的 `Tag`
  状态同时接受 `VariantTag`（MP）与 `VariantName`（JSON），映射到同一 variant。
- 编码：`KindGen` 的 `WriteVariantTag` 同时带 tag/width/name；JSON token 层只写
  `"name"`，MP token 层只写固定宽度 uint。

## 通过项（`cargo run --offline`，0 失败）

- 8 个样本：Unit / Num / Text / Pair / Record / Num(0) / Text("") /
  Text(含 `"`、`\`、换行转义)；每样本三套编码（普通同步、1 字节输出窗口同步、
  真实异步）字节一致；1 字节窗口同步解码与 1 字节 demand 异步解码往返相等。
- **compact JSON wire 逐字节断言**覆盖：
  `{"id":1,"kind":["Unit",null]}`、
  `{"id":2,"kind":["Num",7]}`、
  `{"id":3,"kind":["Text","hi"]}`、
  `{"id":4,"kind":["Pair",[7,"x"]]}`、
  `{"id":5,"kind":["Record",{"code":9,"name":"n"}]}`。
- 错误用例（类别 + 绝对偏移）：
  - 未知 variant name → `UnknownVariant@22`；
  - union 元素超量 `["Unit",null,1]` → JSON `InvalidSyntax@27`；
  - 对象缺字段 `{"id":1}` → `MissingField@8`（**JSON 下字节级可达**）；
  - 字段名未知 → `UnknownField@14`；
  - Num payload 类型不符 → 数字叶子 codec `InvalidSyntax@22`；
  - 截断 → 设备层 Contract；
  - 字段间缺逗号 → JSON `InvalidSyntax@7`。

## 关键结论

1. **复合层 action/ack 序列与 MP 完全一致**：JSON/MP 的差异只落在 token 层
   （`VariantName` vs `VariantTag`、JSON 的 `count: None`、逗号/冒号/花括号）。
   复合层状态机只多接受一种事件/一种 key 形态，格式无关性成立。
2. **格式无关的宽度与名字**：`FieldRef` 一次给出 index/name/tag；
   `WriteVariantTag` 一次给出 tag/width/name。格式层按 layout 选用，复合层与
   产品机不感知格式。
3. **JSON token 层的跨 1 字节窗口状态**：容器栈（各层 entries）、活跃叶子 decoder
   （`json_denco` U64/Str 自身保留半截 token）、字段名/变体名派发上下文、
   `comma_done_` / `colon_pending_` / `null_pos_` 等标点进度；窗口耗尽只返回
   `Progress`，不丢中间态。
4. **JSON 与 MP 的错误可达性差异**：JSON 有 `}`/`]` 结构符，`NeedFieldOrEnd` 可以
   peek `}` 合成 `StructEnd`，因此缺字段在字节级可达 `MissingField`；MP 由 count
   决定结束，缺字段表现为截断/Contract。payload 类型不符在两种格式下都会先被
   叶子 codec 拦成语法/`InvalidTag` 错误，`WrongType` 是防御分支。

## P5：未知长度数组（`NeedElemOrEnd`，已加入）

JSON 数组没有长度头，parser 无法用 count 判断结束，因此新增析取动作
`NeedElemOrEnd { kind }`，JSON token 层的派发规则（1 字节窗口安全）：

- `skip_ws` 后 peek 首字节；Seq 帧内维护独立的 `comma_done_`：
  - 无逗号且 `]` → 消费并弹 Seq 帧、发 `SeqEnd`；
  - 已有元素且 `,` → 消费逗号、置帧内 `comma_done_ = true`（窗口耗尽也安全），
    重进同一动作；
  - 首元素直接起对应叶子 decoder；`[1,]` 尾逗号与 `[1 "x"]` 类缺逗号均报
    `InvalidSyntax`；
- Seq 帧的逗号状态与 struct 字段逗号（`field_comma_done_`）分开，互不串味；
- parser 无元素计数状态（`NumsElem`/`LabelsElem` 只持有输出 `Vec`）。

`J` 增加 `nums: Vec<u64>` / `labels: Vec<String>`：13 个样本（含空数组、单元素、
16 元素、双数组非空）1 字节 sync/async 往返与逐字节 wire 断言通过；新增尾逗号、
截断、元素类型不符 3 个错误用例。编码侧不变（generator 权威给 `count`）。

## 未覆盖

- JSON `Vec<[u8]>`（bytes 叶子）与 `Vec<用户类型>`（元素非 leaf，`kind` 表达不了）；
- `\uXXXX` 转义（`json_denco` 解码器返回 `UnsupportedEscape`；编码器会写但
  无往返验证）；`\t`/`\b`/`\f` 等长度转义的跨窗口组合；
- JSON bytes 叶子（小图不需要）、嵌套 JSON enum、对象字段乱序的专门样本；
- JSON 重复字段名的 `DuplicateField` 用例；顶层消息后的尾随空白/垃圾字节；
- 单个动作的完全流式写出：JSON 编码 token 层先把单动作物化为小 `Vec` 再按窗口
  写出，非预生成计划；若未来要求逐字节即时生成，需要分段 writer。
