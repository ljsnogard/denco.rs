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
- Position（line/column）最多作为 format-layer 的内部/可选诊断状态，**不进入**
  公共错误 trait（2026-12-04 决定）。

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

### 5.6 三种输出所有权与 span/sink 两条路径

#### 先澄清术语

「span + sink 两条路径」不是两种 decoder，而是 format-layer 解析字符串/字节串
时可以采用的两种**产出方式**：

- **span（借用切片）**：format-layer 直接在输入窗口里定位 token 的正文，返回
  一个 borrowed slice，例如 `&'buf str` / `&'buf [u8]`。不复制、不分配；前提是
  输入寿命足够（borrowing decoder / 稳定缓存），且正文不需要转义。
- **sink（写入目标）**：format-layer 把解码/反转义后的字节写入 decoder 提供的
  目标；目标可以是 `String<Global>`、`String<&Arena>`、`Vec<u8, A>`、
  `Box<T, &Arena>` 等。format-layer 只借用 sink，不拥有它。

「owned/arena 写入」说的是 **decoder 的输出所有权模式**，不是 format-layer 的
属性：

- owned：decoder 自己持有 `String<Global>` / `Vec<u8, Global>`，format-layer
  往这个目标写；
- arena handle：decoder 持有 `String<&Arena>` / `Box<T, &Arena>` 等 handle，
  format-layer 仍然只是往 handle 指向的目标写；arena 本身不在 decoder 里；
- borrowing：decoder 不提供 sink，format-layer 只能返回 span。

#### 为什么主要和字符串/字节串有关

标量（`u64`/`f64`/`bool`）和容器头产出的是**小而定长的值/头**，可以直接由
format-layer 返回一个数值/状态，machine 把它写进 `tx`，不需要「目标存储」。
字符串和字节串不同：

- 正文长度可能很大，不能整段塞进返回值；
- 可能需要反转义/UTF-8 校验，不能总是借用；
- 输出目的地由 decoder 的所有权模式决定：模式 1/2 要 sink，模式 3 要 span；
- 混合模式（无转义借用、有转义回退到 sink）需要两条路径同时存在。

所以 span/sink 不是「字符串专用设计」，而是**所有可能需要大块输出的 token**
（字符串、字节串、将来的 raw span）共同的产出方式；只是当前基础类型里只有
字符串/字节串会触发它。

#### format-layer 的接口形状

可以有两种表达：

```text
// 方案 1：format-layer 返回 span 或「需要 sink」信号
read_str_span(rx) -> Borrowed(span) | NeedsSink

// 方案 2：format-layer 直接接收 sink
read_str_into(rx, sink) -> 写入进度
```

更实际的做法是**共享扫描逻辑，两个入口**：

```text
scan_str(rx) -> Borrowed(span) | Escaped { prefix_span, escape_state }
```

- 无转义：返回 `Borrowed`，模式 3 直接用；
- 有转义：decoder 走 sink 路径，把 prefix 和后续反转义字节写入目标；
- 流式窗口：span 不能跨窗口保存，只能走 sink；
- borrowing decoder：尽量走 span，遇到转义则根据其 `Output` 是否支持回退决定
  报错或改用 sink。

关键约束：

- format-layer **不拥有** sink、不创建 arena、不选择 owned/arena/borrow；
- decoder/machine 决定走哪条路径，format-layer 只提供扫描/写入能力；
- 这条边界也解释了为什么 borrowing decoder 必须等 format-layer 定义清楚之后
  才能拍板：它决定了 span 路径是否是 format-layer 的一等能力。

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
6. **Position**：文本格式的 line/column 如需保留，只作为 format-layer 内部
   诊断状态；不扩展 `TrDecodeError`。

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

### 6.4 模型 B 到底在什么情况下有价值？

上一版把模型 B 描述成「同一类型机器跨格式复用」，这个说法过于乐观，需要修正：

- **二进制 `u64`/`str` 与文本 `u64`/`str` 几乎不可能共用同一机器**。JSON 的
  数字要处理十进制/溢出/转义，MessagePack 的整数要选 tag 和定宽 payload；
  JSON 字符串要处理引号/转义/UTF-8，MP `str` 是长度前缀的原始字节。它们的
  stage、错误、窗口边界都不同。
- 因此，**叶子类型的 machine 不应该为了跨格式复用而泛型化**。

模型 B 真正可能有价值的情形只有下面几类：

1. **同族格式/扩展**：JSON 与 JSON5/NDJSON、同一二进制格式的不同版本、
   同一格式的 compact/pretty 变体。它们的 token 语法接近或相同，共享实现有
   明确收益。
2. **仅结构层泛型化**：`struct`/`enum`/`Option`/`Vec` 的**遍历状态机**可以
   与格式无关，只依赖 token 级能力（写容器头、写字段名、调用子机器）。
   叶子 `u64`/`str` 仍然按格式各写各的。这不是「同一类型机器跨格式复用」，
   而是「结构遍历层复用 + 叶子层格式特化」。
3. **多个格式共享同一个底层 token 子集**：例如两个格式都用同一种 varint/
   zigzag/长度头；可以把这小组 token 做成共享工具，但不应把整个 format-layer
   抽象成通用模型。

结论：模型 B 不是「让所有格式的 u64/str 共用机器」；如果将来要做，目标应是
**结构层**或**同族格式**，而不是文本/二进制通吃。当前选模型 A 是合理的。

## 7. `TrFormat` marker 已删除

`abs_denco::format::TrFormat` 原来只是空 marker，`Json` / `MessagePack` 等是空
struct；它只能表达「格式身份」，不能表达 token 能力，体积上也没有必要。

**2026-12-04 决定：删除整个 `abs_denco::format` 模块。** 格式由具体 crate 的
encoder/decoder 类型自证；真正需要 token 契约时，直接在具体格式 crate 里定义
`FormatCtx`（模型 A）。如果未来真的需要跨格式共享，再加真正的 token trait，
不要先留一个空 marker。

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
4. 再评估是否需要 TokenBuf、通用 trait；Position 已决定不进入公共错误 trait。

## 9. 已拍板与仍待定

已拍板：

1. **模型 A**：每个格式 crate 自己的 `FormatCtx`；暂不做 `abs_denco` 通用 token
   trait。
2. **`TrFormat` marker 删除**：`abs_denco::format` 模块已移除。
3. **Position 不进入公共错误 trait**：denco 主要面向网络应用，line/column 主要
   服务文本调试；最多作为 format 层内部/可选诊断状态，不扩展
   `TrDecodeError`。

仍待定：

1. format-layer 的字符串/字节串接口：先做 sink，还是同时做 span+sink？
   这取决于下一轮 probe 对 borrowing decoder 的验证结果。
2. 如果未来做模型 B，是否只做「结构层泛型化」，而不是叶子类型跨格式复用？


## 10. 实施记录（2026-12-04）

本轮已按模型 A 落地 **字符串 token** 的 format-layer（span/sink 两条路径），并继续把
`u64` token 迁入 format-layer。

### 10.1 新增模块

- `json_denco::format_`
  - `EncodeFormat`：JSON 字符串开闭引号、`\n`/`\t`/`\"`/`\\` 转义、输出不足时的
    pending 小 scratch；`u64` 十进制 token 的逐位写出；
  - `DecodeFormat`：sink 路径 `read_str_into`（反转义 + UTF-8 校验）、span 路径
    `read_str_span`（无转义 + 稳定输入），以及 `u64` 十进制扫描/溢出判定。
- `mp_denco::format_`
  - `EncodeFormat`：fixstr/str8/str16/str32 长度头、fixarray/array16/array32
    长度头、bin8/16/32 长度头、`u64` 的 fixint/uint8/16/32/64 tag/payload；
  - `DecodeFormat`：sink 路径 `read_str_into`（长度头 + body + UTF-8 校验）、
    span 路径 `read_str_span`、`read_bin_into`、`read_array_header`，以及 `u64`
    tag/payload 扫描。

两个模块都是 `pub(crate)`：本轮先把边界跑通，不承诺公共 API。

### 10.2 与现有类型机器的接线

- `json_denco::en::StrEncoder` / `mp_denco::en::StrEncoder` / 各自的
  `U64Encoder` 都持有一个 `format_: EncodeFormat`；machine 同时借用输入状态与
  format 状态。
- `json_denco::de::StrDecoder` / `mp_denco::de::StrDecoder` / 各自的
  `U64Decoder` 都持有一个 `format_: DecodeFormat`；sink 目标仍是 decoder 自己的
  `Vec<u8, A>`。
- `BorrowingStrDecoder` 走 `read_str_span`，不分配新目标。
- 长度头、引号、转义、UTF-8 校验、数字格式化/扫描从类型机器/decoder 移入
  format 模块；类型机器只保留 `pos`、`stage`、`total` 等进度。
- 数组父状态现在持有子 `U64Encoder` / `U64Decoder`，子对象各自带 format
  状态；父机器通过子 `machine()` 反复推进子状态机。

### 10.3 已验证

- JSON 字符串普通往返、1 字节输出/输入、转义编解码；
- JSON borrowing 遇到转义返回 `UnsupportedEscape`；
- JSON/MP owned 与 borrowing 两条路径都支持 UTF-8；
- MP `str` 的 fixstr/str8/str16/str32 头选择仍通过既有测试；
- 同步/异步驱动不需要任何修改，`sansio_` 测试仍通过。

测试数量：JSON 15 basic + 4 sansio + 3 async_runtime，MP 10 basic + 4 sansio + 3 async_runtime，abs_denco 2。

### 10.4 本轮未覆盖

- 当前已实现类型的 token 语法已全部迁入 format-layer：JSON 的字符串/u64/
  `[`/`,`/`]`，MP 的 str/u64/array/bin 长度头与 tag。
- 仍待迁移的是“格式配置/策略”而不是 token 语法：pretty/compact、字段模式、
  数字/字节数组表示策略尚未进入 `FormatCtx`。
- pretty/compact、字段模式、数字/字节数组表示策略尚未进入 `FormatCtx`。
- JSON `\uXXXX`、代理对、完整 JSON 空白/数字语法尚未实现。
- 跨窗口 span 契约已定义并测试，见第 11 节；结论是 borrowing decoder 不做窗口
  累积，跨窗口改用 owned/arena sink 路径。


## 11. 跨窗口 span 契约（2026-12-04）

### 11.1 契约

`TrBorrowingDecoder::Output` 是单个连续 `&'buf T`，而每次 `feed` 的切片是独立
窗口。两个窗口的字节在内存上不连续，无法在不复制的前提下拼成一个 `&'buf str`。
因此契约定为：

- 一个 token 必须完整落在**一次** `feed` 的切片内；
- 若 format 层发现 token 不完整（缺闭合引号、缺 body、缺长度头等），返回
  `NotContiguous`；
- borrowing decoder 不跨 `feed` 累积 span，不会把片段当成成功；
- token 跨窗口时，调用方应改用 owned/arena decoder 的 sink 路径；
- `NotContiguous` 是格式错误 kind：`JsonDecodeKind::NotContiguous` /
  `MpDecodeKind::NotContiguous`。

这不是实现缺陷，而是零拷贝输出的类型约束：`&'buf str` 不可能由两个不相邻的
`&'buf [u8]` 拼成。若未来需要“跨窗口但最终仍借用”的输出，只能引入额外的稳定
缓冲区（arena/累积缓冲），那时输出语义已不再是“借用输入”，而是“借用 arena”。

### 11.2 实现

- JSON `DecodeFormat::read_str_span`：缺闭合引号 -> `NotContiguous`；
- MP `DecodeFormat::read_str_span`：缺 tag/长度头/body -> `NotContiguous`，
  长度字段溢出仍为 `LengthOverflow`；
- `str_span_error_` 把 `UnexpectedEof` 映射为 `NotContiguous`，保留
  非 EOF 的格式错误。

### 11.3 测试

- JSON `borrowing_span_cross_window_contract_`：先喂 `"hel`，断言
  `NotContiguous`，decoder 无法交出输出；
- JSON `owned_sink_cross_window_contract_`：喂 `"hel` + `lo"`，sink 路径成功
  得到 `"hello"`；
- MP `borrowing_span_cross_window_contract_`：喂 `\xa5h`，断言
  `NotContiguous`；
- MP `owned_sink_cross_window_contract_`：喂 `\xa5hel` + `lo`，sink 路径成功；
- 既有 `zero_copy_str_borrows_input_` 继续验证完整单窗口时输出指针等于输入正文。

### 11.4 结论

跨窗口 span 契约已经验证：borrowing decoder 明确拒绝跨窗口，owned/arena sink
路径正常处理跨窗口。将来若要“跨窗口且零拷贝”，需要 arena/累积缓冲方案，不能
伪装成输入借用。


## 12. 真实异步运行时下的背压/取消测试（2026-12-04）

### 12.1 设备与驱动

测试使用 `tokio::io::duplex(capacity)` 作为真实异步设备：

- 写端经 `buffex_tokio_adapt::BuffWrite`（环 4 KiB）适配成 `TrBuffWrite<u8>`；
- 读端经 `BuffRead` 适配成 `TrBuffRead<u8>`；
- 驱动仍是 `tests/support/mod.rs` 中的 `encode_async_` /
  `decode_async_`，与 `sansio_.rs` 使用同一套 machine/format-layer；
- 取消令牌来自 `cantok_rs::CancellationSource`，通过
  `may_cancel_with` 进入 `read_async` / `write_async`。

### 12.2 背压

`duplex(32)` + 4 KiB 环 + 64 KiB 字符串：

- 写端环很快被填满，`write_async` 因 duplex 容量有限而挂起；
- 读端同时解码，设备排空后写端被唤醒；
- 最终编码字节数正确（JSON 64 KiB + 2，MP 64 KiB + 5 的 str32 头），
  解码文本等于原字符串；
- 全程在 5 秒超时内完成。

这验证了背压不是“死循环/空转”，而是真正的异步等待与恢复。

### 12.3 取消

两个取消用例：

1. **写端背压等待时取消**：duplex 容量 16、无人读取，编码 1 MiB 字符串；
   20ms 后取消，编码 future 返回 `Err`，不永久 park；
2. **读端等待时取消**：duplex 保持打开但不发送数据，20ms 后取消解码，
   解码 future 返回 `Err`。

取消错误经驱动包装为 `DriveError::Io(..)`（设备错误标签由
`abs_buff`/适配器给出）；测试只断言 `is_err()` 与超时，不依赖具体错误文本。
两个用例都在 5 秒超时内返回。

### 12.4 覆盖

- JSON 与 MP 各 3 个 async_runtime 测试：
  - `duplex_backpressure_roundtrip_`
  - `encode_cancel_under_backpressure_`
  - `decode_cancel_while_waiting_`
- 所有测试使用 `#[tokio::test(flavor = "current_thread")]`，不依赖多线程调度；
- 测试文件：`json_denco/tests/async_runtime_.rs`、`mp_denco/tests/async_runtime_.rs`，
  共用驱动在各自 `tests/support/mod.rs`。
