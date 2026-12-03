# 高性能 JSON / MessagePack 实现调研：哪些做法能迁到 sans-io

**结论**：能迁移的是「per-type 快路径 + 格式/token 层 + borrowed/copied 字符串 +
按窗口 SIMD 扫描 + 数字表示策略 + 位置跟踪」；不能直接迁移的是 serde 的递归
Visitor 调用栈和阻塞式 `Read`/`Write` 驱动；simd-json / sonic-rs 的整段两阶段
解析只适合 borrowing（整段稳定输入）路径。

调研对象：`serde_json`、`rmp`/`rmp-serde`、simd-json、sonic-rs、struson。本地
`serde_json` 1.0.154 与 `rmp` 0.8.15 源码已逐段核对。

---

## 1. serde_json

### 1.1 Serializer / Formatter 分层

`Serializer<W, F = CompactFormatter>` 只持有 `writer: W` 与 `formatter: F`。
类型层的 `serialize_u64` 不自己格式化数字，而是委托给 formatter：

```rust
fn serialize_u64(self, value: u64) -> Result<()> {
    self.formatter.write_u64(&mut self.writer, value).map_err(Error::io)
}
```

`Formatter` 负责「token 长什么样」（数字、转义、数组/对象分隔符、pretty 缩进），
`W` 负责「字节写到哪里」。`CompactFormatter` / `PrettyFormatter` 是同一个
Serializer 的两种 token 策略。

来源：<https://docs.rs/serde_json/latest/src/serde_json/ser.rs.html>

### 1.2 标量快路径

- 整数：`itoa::Buffer::new()` 在栈上格式化，再 `write_all`；没有堆分配。
- 浮点：`zmij::Buffer::new()`（ryu 系）`format_finite`，同样栈上缓冲。
- `write_number_str` 接收已经渲染好的数字字符串（任意精度/自定义数字）。
- `serialize_f32/f64` 先 `classify()`：`NaN`/`Infinity` 走 `write_null`，
  而不是让 formatter 输出非法 JSON。

### 1.3 字符串与转义

`format_escaped_str_contents` 用一张 256 字节的 `ESCAPE` 查找表：

```rust
let escape = ESCAPE[byte as usize];
if escape == 0 { continue; }          // 不需要转义，整段继续
formatter.write_string_fragment(writer, string_run); // 一次写一段
formatter.write_char_escape(writer, char_escape);    // 只写转义序列
```

也就是说：无转义的连续片段直接 `write_all`，只有需要转义的字节才拆开；
`\u00XX` 用 `HEX_DIGITS` 表拼 6 字节。`Formatter::write_byte_array` 默认把
`[u8]` 写成整数数组，子类 formatter 可以改成 hex/base64。

### 1.4 Deserializer 与 Read 抽象

`Deserializer<R: Read<'de>>` 把输入抽象成 `Read` trait；`SliceRead` / `StrRead` /
`IoRead` 三个实现。关键差异：

- `SliceRead`/`StrRead`：整段输入在内存里，字符串**无转义**时返回
  `Reference::Borrowed(&'de str)`，完全不拷贝；
- `IoRead`：从 `std::io::Read` 流式读，字符串总是进 `scratch: Vec<u8>`，
  返回 `Reference::Copied`；
- `Reference<'b, 'c, T> { Borrowed(&'b T), Copied(&'c T) }` 把「借用还是拷贝」
  在类型上区分开。

`SliceRead::parse_str_bytes` 的快路径：

```rust
self.skip_to_escape(validate);
match self.slice[self.index] {
    b'"' if scratch.is_empty() => {
        let borrowed = &self.slice[start..self.index];
        self.index += 1;
        return result(self, borrowed).map(Reference::Borrowed);
    }
    ...
}
```

`skip_to_escape` 先用 `memchr2(b'"', b'\\')` 或 SWAR（64 位块 + Mycroft 算法）
跳过普通字符，再逐字节处理转义/控制字符。

来源：<https://docs.rs/serde_json/latest/src/serde_json/read.rs.html>

### 1.5 数字解析

`Deserializer::parse_integer` 用 `u64` 累积数字，溢出时切换到
`parse_long_integer` 走 `f64`；`ParserNumber` 区分
`U64 / I64 / F64 / String(arbitrary_precision)`。类型层的
`deserialize_u64` / `deserialize_i64` / `deserialize_f64` 各自选择目标表示。

来源：<https://docs.rs/serde_json/latest/src/serde_json/de.rs.html>

### 1.6 位置与 RawValue

- `Position { line, column }` 由 reader 维护，错误只在出错时 `fix_position`，
  热路径不做行列计算。
- `RawValue` 在反序列化时把原始字节缓冲下来，交给用户延迟解析；适合
  「先跳过/转发，稍后再解析」的场景。

---

## 2. rmp / rmp-serde

`rmp` 的低层函数就是把 MessagePack 的 per-type tag 选择写成函数：

```rust
pub fn write_uint<W: RmpWrite>(wr: &mut W, val: u64) -> Result<Marker, ...> {
    if val < 256 { write_uint8(wr, val as u8) }
    else if val < 65536 { write_u16(wr, val as u16).and(Ok(Marker::U16)) }
    else if val < 4294967296 { write_u32(wr, val as u32).and(Ok(Marker::U32)) }
    else { write_u64(wr, val).and(Ok(Marker::U64)) }
}
```

`write_str_len` / `write_array_len` 同理选择 fixstr/str8/16/32、
fixarray/array16/32。`read_*` 先读 marker，再按 marker 读固定宽度 payload。

`RmpWrite` / `RmpRead` 是阻塞式 `Write`/`Read`（或 `ByteBuf`），不处理
「输出缓冲满 / 输入暂时不够」；这是 sans-io 需要补上的部分。

来源：<https://docs.rs/rmp/latest/src/rmp/encode/uint.rs.html>、
<https://docs.rs/rmp/latest/src/rmp/encode/str.rs.html>

---

## 3. simd-json / sonic-rs / struson

- **simd-json**：两阶段。Stage 1 用 SIMD 找结构字符（`{ } [ ] , "`）并做 UTF-8
  校验，产出 structural indexes；Stage 2 按 indexes 建 tape。`parse_many` 支持
  一段缓冲里多条文档。前提是**整段可写、可 padding 的缓冲**。
  <https://simdjson.org/about/>、<https://simdjson.org/api/0.9.1/md_doc_parse_many.html>
- **sonic-rs**：SIMD 主要用在跳过空白、扫描字符串、数字解析；配合 arena 和
  「直接解析到 struct」减少中间 Value。
  <https://github.com/cloudwego/sonic-rs>
- **struson**：Gson 风格的流式 JSON reader/writer，低层事件 API，强调不把整棵
  文档放进内存；它最接近 sans-io 的「事件粒度」，但仍然是 pull/push 式
  `Read`/`Write`，不是可 `feed` 的显式状态机。
  <https://docs.rs/struson/latest/struson/>

---

## 4. 迁移映射

| 技术 | 出处 | 能否迁移 | 在 denco 的落点 |
| --- | --- | --- | --- |
| `itoa` / `ryu`/`zmij` 标量 token | serde_json | 能 | encoder/ctx 拥有的 `TokenBuf`；机器不持有 |
| `Formatter` 分层 | serde_json | 能 | 格式/token 层 + encoder 缓冲 |
| 256 字节 `ESCAPE` 表 | serde_json | 能 | JSON 格式层的 `write_str_chunk` |
| `Reference::Borrowed/Copied` | serde_json | 能 | `TrBorrowingDecoder` 与 owned decoder 的区分 |
| `skip_to_escape` 的 memchr/SWAR | serde_json | 能（按窗口） | borrowing decoder 的切片扫描；窗口末尾保留转义状态 |
| `parse_integer` 溢出转 f64 | serde_json | 能 | 数字 decoder 的 `ParserNumber` 策略 |
| `Position { line, column }` | serde_json | 能 | decoder 状态；机器只报告字节偏移 |
| `RawValue` | serde_json | 能 | raw span 借用 decoder |
| `write_uint` tag 选择 | rmp | 能 | MP 格式层 |
| `RmpWrite`/`RmpRead` | rmp | **不能** | 阻塞式，无 `Progress`；只借 tag 逻辑 |
| serde `Visitor` 递归 | serde | **不能** | 需要显式 per-type 状态机 |
| simd-json 两阶段/tape | simd-json | 部分 | 只适合 borrowing（整段稳定输入）；流式路径要退回窗口扫描 |
| sonic-rs SIMD 扫描 | sonic-rs | 部分 | 按当前 `rx` 窗口扫描；窗口边界保留状态 |
| struson 流式事件 | struson | 能（思路） | 决定事件粒度（字符串 chunk、数组元素、map key） |

---

## 5. 对 denco 的具体建议

1. **补一个格式/token 层**（最重要）：
   - `FormatEncode` / `FormatDecode` 负责 `write_u64`、`write_i64`、`write_f64`、
     `write_str_chunk`、`write_array_header`、`write_map_header` 等；
   - `TokenBuf` 由 encoder/decoder/ctx 拥有，机器只借用；`itoa`/`ryu` 往
     `TokenBuf` 里写，机器再把切片交给 encoder 复制/挂链；
   - MP 的 tag/payload 选择从 per-type 机器里抽到格式层，避免每个类型重复
     `tag_` 逻辑。
2. **字符串走 Borrowed/Copied 两条路**：
   - 在 borrowing decoder 里用 `memchr2(b'"', b'\\')` 或 SWAR 扫描当前窗口；
     无转义直接返回 `&'buf str`；有转义才把前缀/转义写进 decoder 自己的
     `String`/arena；
   - 流式 decoder 在窗口边界只消费已确认的前缀，保留 `Escape` 状态，返回
     `Progress`；不要求整段输入。
3. **数字策略**：
   - 用 `ParserNumber { U64, I64, F64 }` 这类枚举表达解析结果；
   - 数字累积用快路径（按 8 字节/SWAR 或 `atoi` 风格），溢出再走慢路径；
   - 写侧用 `itoa`/`ryu` 到 `TokenBuf`，不要每 token `to_string()`。
4. **位置与错误**：
   - decoder 维护 `line/column` 或至少绝对字节偏移；`read`/`sum` 已够
     机器层报告，行列只用于最终错误展示；
   - `RawValue` 等价物：一个直接返回输入 span 的 borrowing decoder，供
     unknown field / 延迟解析。
5. **不要迁移的部分**：
   - serde 的递归 `Serialize`/`Deserialize` + Visitor 调用栈：它无法在
     `.await`/`Progress` 处挂起；继续保持显式 per-type 状态机；
   - `IoRead` 的阻塞读、`RmpRead/RmpWrite` 的阻塞语义：只借 token 逻辑；
   - simd-json 的整段两阶段/tape：只在 borrowing（稳定整段输入）路径使用；
     流式路径用「窗口扫描 + 状态跨窗口」。
6. **验收**：
   - 1 字节输出/输入仍能跑通（现有 JSON/MP 测试已具备）；
   - 增加「无转义字符串零拷贝」「有转义回退到 owned」「数字溢出转 f64」
     三类用例；
   - 用 `memchr`/SWAR 的扫描路径与逐字节路径做结果一致性测试。

---

## 6. 参考

- serde_json：<https://docs.rs/serde_json/latest/serde_json/>，
  <https://docs.rs/serde_json/latest/src/serde_json/ser.rs.html>，
  <https://docs.rs/serde_json/latest/src/serde_json/de.rs.html>，
  <https://docs.rs/serde_json/latest/src/serde_json/read.rs.html>
- rmp：<https://docs.rs/rmp/latest/rmp/>，
  <https://docs.rs/rmp/latest/src/rmp/encode/uint.rs.html>
- simd-json：<https://simdjson.org/about/>，
  <https://simdjson.org/api/0.9.1/md_doc_parse_many.html>
- sonic-rs：<https://github.com/cloudwego/sonic-rs>
- struson：<https://docs.rs/struson/latest/struson/>
