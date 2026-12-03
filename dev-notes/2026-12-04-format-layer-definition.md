# format-layer 的定义与对 denco 现有设计的影响

**结论（2026-12-04）**：format-layer 是「某个格式的 token 字节表示 + 该格式的
语法/配置状态」这一层，是 trait、具体格式实现和配置对象的组合；它不只属于
JSON/YAML/TOML，MessagePack、CBOR、Postcard 等二进制格式同样有 format-layer，
只是 token 形态不同。它不应该进入 `TrEncoder<T>` / `TrDecoder<T>` 的签名，也
不应该拥有输出目标、arena、IO 或驱动；它由具体 encoder/decoder 持有，machine
借用并调用。第一阶段建议先做「每个格式自己的 format 对象」，不要在 `abs_denco`
里过早抽一个跨格式通用 token trait。

---

## 1. 一句话定义

> format-layer 回答「一个语义 token 在这套格式里长什么样、怎么被识别」；它不
> 回答「要编码哪个 Rust 值、容器怎么遍历、字节从哪来/到哪去」。

这里的「语义 token」至少包括：

- 标量：整数、浮点、布尔、nil；
- 字符串：正文、转义、编码（UTF-8/UTF-16 等）；
- 字节串：二进制 payload 或文本化表示；
- 容器头：数组/映射/结构体的长度、tag、分隔符；
- 字段名 / 键：命名模式与位置模式的差别；
- 格式配置：compact/pretty、数字表示、字段模式、深度/长度上限等。

## 2. 它是什么：三个组成部分

### 2.1 trait：能力契约

format-layer 的 trait 描述「格式实现者能做什么」，例如：

```text
FormatEncode:
  write_u64 / write_i64 / write_f64 / write_bool / write_null
  write_str_chunk / write_bytes_chunk
  write_array_header / write_map_header
  write_field_name
  begin_value / end_value（或等价的分隔符状态推进）

FormatDecode:
  peek_token / read_u64 / read_i64 / read_f64 / read_bool / read_null
  read_str_span / read_str_into / read_bytes
  read_array_header / read_map_header / read_field_name
  skip_ws（文本格式）
```

注意：这组方法只是**候选形状**，不是本轮最终 API。关键是它们都是 token 级操作，
不涉及 `T`、字段遍历、IO 或 allocator。

### 2.2 具体类型：每个格式一个实现

- `JsonFormat`：引号、转义、空白、逗号/冒号、pretty 缩进、数字十进制表示；
- `MessagePackFormat`：tag、长度头、bin/str/array/map 的字节布局；
- `YamlFormat` / `TomlFormat`：缩进/键值/多行字符串等；
- `PostcardFormat`：varint、zigzag、endianness，没有 tag；
- 将来 CBOR 等同理。

这些具体类型由 `json_denco` / `mp_denco` 这类格式 crate 提供；它们可以复用
`abs_denco` 的 trait，但不要求所有格式共用一套 token 方法。

### 2.3 配置对象：格式状态与策略

format-layer 还持有跨 token 的格式状态/配置：

- compact / pretty；
- 命名 / 位置字段模式；
- 字符串转义策略；
- 数字表示策略（如 u64 是否总是用最宽 tag、浮点是否允许 NaN）；
- 字节串表示（数字数组 / base64 / hex / 原生 bin）；
- 深度/长度限制；
- 文本格式的逗号/缩进/行首状态。

配置的生命周期由 encoder/decoder 决定：一次性对象可以每条消息新建，也可以
由调用方复用配置对象；machine 只借用，不拥有。

## 3. 它不是什么

| 不是 | 原因 |
| --- | --- |
| 不是 IO / 驱动 / 同步异步层 | 只接收 `&[u8]` / `&mut [u8]` 窗口，不碰 socket/ring/await/cancel |
| 不是 `TrEncoder<T>` / `TrDecoder<T>` | 那两个是类型层入口；format-layer 只是它们内部使用的 token 工具 |
| 不是类型状态机 | u64/str/array 的阶段、进度、子状态仍由类型 machine 持有 |
| 不是容器遍历 / derive / 字段名生成 | 这些属于类型层/用户类型层 |
| 不是输出目标所有者 | `String` / `Vec` / arena handle 由 decoder 按三种所有权模式准备 |
| 不是 allocator/arena | 不创建 arena，不决定 `Global` / `&Arena` / `&mut Arena` |
| 不是错误重试/取消策略 | 可以产生格式错误 kind，但不负责 IO 错误与重试 |
| 不是跨格式通用的「万能 token 模型」 | JSON 的转义与 MP 的 tag 差异太大；通用 trait 只能到语义层，不能强行统一字节层 |

## 4. 它只影响 JSON/YAML/TOML 吗？

不是。所有有「格式语法」的格式都有 format-layer：

| 格式类型 | format-layer 的主要内容 | 是否仍需要独立层 |
| --- | --- | --- |
| JSON | 引号/转义/空白/逗号/冒号/pretty | 需要 |
| YAML / TOML | 缩进、键值、多行字符串、注释 | 需要 |
| MessagePack | tag、长度头、容器头、bin/str/array | 需要 |
| CBOR | major type、附加信息、长度 | 需要 |
| Postcard | varint、zigzag、endianness、无 tag | 需要，但更薄 |
| 纯 schema 二进制 | 字段顺序固定，可能只有 varint/定长整数 | 仍然有，只是 token 很少 |

区别在于：

- **文本格式**的 format-layer 还要处理空白、转义、pretty、字段名；
- **二进制格式**的 format-layer 主要处理 tag/长度/字节序；
- 没有 tag 的格式仍然有「整数怎么表示」「容器长度怎么表示」的 token 规则。

所以 format-layer 不是文本格式专属；只是文本格式的 token 规则更复杂。

## 5. 与现有 denco 设计的关系

### 5.1 不变的接口

以下保持现状：

- `TrEncoder<T>` / `TrEncoderMachine` 的 `feed(&mut [u8])`；
- `TrDecoder<T>` / `TrDecoderMachine` 的 `feed(&[u8])`；
- `TrBorrowingDecoder` 的零拷贝入口；
- `try_into_output(self)`；
- 三种 decoder 输出所有权（decoder 自持 / arena handle / 零拷贝）；
- allocator 作为 decoder 类型参数；
- 同步/异步驱动只接触 machine，不接触 format-layer。

format-layer 不进入这些 trait 的签名。它由**具体 encoder/decoder 类型**持有，
machine 通过 `&mut FormatCtx` 借用。

### 5.2 machine 的借用关系变化

现在（基础类型）：

```text
Encoder/Decoder
  ├─ 输入引用或输出目标
  ├─ ...EncodeState / ...DecodeState
  └─ machine() -> Machine<'a> { state: &'a mut State, target: &'a mut Target }
```

加入 format-layer 后：

```text
Encoder/Decoder
  ├─ 输入引用或输出目标
  ├─ ...EncodeState / ...DecodeState
  ├─ FormatCtx（具体格式对象 + 配置）
  └─ machine() -> Machine<'a> {
         state: &'a mut State,
         target: &'a mut Target,
         format: &'a mut FormatCtx,
     }
```

`feed` 签名不变；格式调用发生在 machine 内部，例如：

```rust
// 概念示意
match state.stage_ {
    Stage::Number => format.write_u64(state.value_, tx, &mut written)?,
    Stage::StrBody => format.write_str_chunk(state.chunk_, tx, &mut written)?,
    ...
}
```

### 5.3 谁调用谁

| 时机 | 调用方 | 被调用方 | 说明 |
| --- | --- | --- | --- |
| 构造 | 调用方 | `Encoder::new` / `Decoder::new` | 选择具体格式类型与配置 |
| 取机器 | 驱动 | `TrEncoder::machine` / `TrDecoder::machine` | 返回借用 state/target/format 的 machine |
| 推进 | 驱动 | `TrEncodeMachine::feed` / `TrDecodeMachine::feed` | 唯一推进入口 |
| token 写入/读取 | 类型 machine | format-layer | 格式语法与 token 表示 |
| 容器结构 | 父类型 machine | 子类型 machine | 元素/字段的语义推进 |
| 输出提取 | 驱动 | `TrDecoder::try_into_output` | decoder 决定 owned/arena/borrow |
| IO/背压/取消 | 驱动 | 设备 | format-layer 完全不知道 |

### 5.4 错误的归属

- format-layer 产生**格式/token 错误 kind**：非法转义、非法 tag、长度溢出、
  非法数字、非法 UTF-8 等；
- 类型 machine 知道当前 `read` / `sum` 或 `written` / `sum`，负责把 format
  错误重定位到自己的偏移（现有 `rebase_` 模式）；
- `TrDecodeError` / `TrEncodeError` 仍是 machine 层契约；
- Position（line/column）更适合放在 format-layer 的状态里（文本格式），但
  是否进入 `TrDecodeError` 需要单独决定。

### 5.5 TokenBuf 的归属

现在基础类型没有 TokenBuf：

- `u64` 直接逐位写；
- 字符串直接写值切片；
- MP 长度头直接按字节写。

引入 format-layer 后，也不应假设一定要有可增长的 TokenBuf：

- 整数/f64 的 token 可以写入固定大小的栈缓冲（f64 最多几十字节）；
- 字符串的转义可以逐片段直接写 `tx`；
- 只有确实需要「先完整构造 token 再决定写到哪里」的格式，才需要 TokenBuf；
- 如果需要一个可增长的 TokenBuf，它属于 encoder/decoder（allocator-aware），
  不属于 machine，也不属于 format-layer 的输出存储。

### 5.6 三种输出所有权与零拷贝

format-layer 不决定输出模式，但会影响字符串 token 的读取方式：

- 模式 1/2（owned/arena handle）：decoder 提供 `String<A>` / `Vec<u8, A>` 目标；
  format-layer 把解码后的 chunk 写入目标（或返回 span 由 machine 写入）；
- 模式 3（零拷贝）：decoder 不提供目标，format-layer 必须能返回输入中的
  borrowed span（例如 `&'buf str`）；
- 混合（有转义回退到 owned/arena）：需要 format-layer 同时表达
  `Borrowed(span)` 与 `Copied` 两条路径，decoder 决定最终 `Output`。

因此 format-layer 的字符串接口至少要考虑：

```text
read_str_span(rx) -> Borrowed(span) | NeedsEscape
read_str_into(rx, sink) -> 写入目标
```

或者由 decoder 选择调用哪条路径；不能让 format-layer 自己持有输出目标。

## 6. 对现有代码的具体影响

### 6.1 需要改的部分

1. **每个 encoder/decoder 增加 format 上下文字段**（具体格式对象 + 配置）；
2. **每个 machine 增加一个 `&mut FormatCtx` 借用**；
3. **把 token 逻辑从 per-type machine 移到 format-layer**：
   - JSON：数字格式、引号/转义、数组逗号/方括号、字段名/冒号；
   - MP：uint/str/bin/array 的 tag 与长度头选择；
4. **容器头集中化**：JSON `[u8]` / `[u64]` 目前各自写 `[`/`,`/`]`，MP 各自写
   fixarray/array16/array32；这些应进 format-layer；
5. **错误 kind 与偏移的重定位**：format-layer 返回 kind，machine 负责 rebase；
6. **Position**：文本格式的 line/column 由 format-layer 状态维护，错误类型
   决定是否暴露。

### 6.2 不需要改的部分

- `TrEncoder` / `TrDecoder` 的公共 trait 签名；
- `feed` 的 buffer/status 契约；
- 同步/异步驱动；
- 三种 decoder 输出所有权；
- allocator 三级约定；
- 目录拆分与命名规则；
- `try_into_output` 的一次性语义。

### 6.3 两种落地模型

**模型 A：每个格式 crate 自己的 format 对象（建议先做）**

```text
json_denco::format::JsonFormat
mp_denco::format::MpFormat
```

- 各自定义 `FormatEncode` / `FormatDecode`（或内部方法），类型 machine 调用；
- `abs_denco` 不需要新增通用 token trait；
- 改动小、可先验证 JSON 与 MP 的差异；
- 跨格式复用类型 machine 暂时不做。

**模型 B：abs_denco 提供通用 FormatEncode/FormatDecode，类型 machine 泛型化**

- `U64EncodeMachine<F>` 等跨格式复用；
- 需要处理不同格式的 token 能力差异（JSON 字段名、MP tag、Postcard varint）；
- 设计面大，容易过度抽象；
- 只有在模型 A 证明「同一类型机器确实能跨格式复用」后再考虑。

建议先做模型 A；模型 B 是后续优化，不是当前定义的一部分。

## 7. 对 `TrFormat` marker 的处理

当前 `abs_denco::format::TrFormat` 是一个空 marker，`Json` / `MessagePack` 等
是空 struct。它只能表达「格式身份」，不能表达 token 能力。

建议：

- 短期保留它作为**格式身份标记**（或者删除，避免误以为它已经是 format-layer）；
- 真正的 token 契约放在具体格式 crate 的 `FormatEncode` / `FormatDecode`；
- 如果模型 B 落地，再把 token trait 提升到 `abs_denco`，并让 `TrFormat`
  继承/组合这些能力 trait。

## 8. 对下一轮 probe 的影响

下一轮不应该先假设 TokenBuf 存在，而应该：

1. 用模型 A 为 JSON 和 MP 各写一个最小 `FormatCtx`；
2. 让现有 `u64` / `str` / `[u8]` / `[u64]` machine 改成调用 format 方法；
3. 验证：
   - 1 字节窗口仍可推进；
   - 无转义 JSON 字符串可返回 borrowed span；
   - 有转义时能回退到 decoder 目标；
   - MP 的长度头/tag 不再散落在每个类型文件；
   - 同步/异步驱动不需要任何改动；
4. 再评估是否需要 TokenBuf、Position、通用 trait。

## 9. 需要用户拍板

1. 先做模型 A（每格式自己的 format 对象），还是直接做模型 B（abs_denco 通用
   token trait）？
2. format-layer 的字符串接口按「span + sink 两条路径」设计，还是先只做
   owned/arena 写入，borrowing 继续由单独 decoder 实现？
3. `TrFormat` marker 保留为身份标记，还是本轮删除？
4. Position 先放 format 状态、不进入公共错误 trait，是否可以接受？
