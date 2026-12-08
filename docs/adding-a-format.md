# 新增一种格式：以 CBOR 与 TOML 为例

> 当前仓库只实现 JSON 与 MessagePack；本文是**扩展指南**，不是已完成的功能。
> 目标：说明新增一种格式时，哪些东西必须写、哪些东西一行都不用改。
>
> 返回 [README](../README.md)。

## 1. 扩展点只有三层

```text
用户类型 + derive（完全不用改）
      ↕  TrMessageDecoder / TrMessageEncoder
产品机（新格式 crate：解码 / 编码循环）
      ↕  TokenEvent / DecodeAction / EncodeAction / EncodeAck
token 层（新格式 crate：唯一必须新写的部分）
      ↕  字节
字节流
```

- **`abs_denco::message`（格式无关）**：`TrMessageDecoder` / `TrMessageEncoder`
  定义语义 token 与动作。derive 生成物只实现这两个 trait，所以**用户类型与
  derive 完全不用改**。
- **新格式 crate（格式相关）**：唯一必须新写的部分。它把字节流解析成
  [`TokenEvent`](../abs_denco/src/message/primitives_.rs)（`StructBegin` /
  `SeqBegin` / `FieldKey` / `Value` / `Null` / `VariantName` …），把
  `DecodeAction` 翻译成「下一次读什么」；编码侧把 `EncodeAction` 写成字节，
  再用 `EncodeAck` 推进 generator。
- **驱动层与 wrapper**：驱动只认 `TrDecoder` / `TrEncoder`，所以 `sync` /
  `buffex` / `tokio` / `smol` / `compio` **一行不用改**；wrapper 是 20 行左右的
  固定胶水（持有 parser、状态、配置，实现 `TrDecoder<P::Output>`）。

## 2. CBOR：与 MessagePack 同构的 token 层

CBOR（RFC 8949）与 MessagePack 的语义模型几乎一一对应，因此它是最短的路径：
**照 `mp_denco` 的 product machine 抄动作分支，只换头字节解析**。下面的代码是
骨架（`…` 处按 `mp_denco` 的对应分支补全，不是完整实现）。

| CBOR major type | 语义 | denco `TokenEvent` |
| --- | --- | --- |
| 0 / 1 | unsigned / negative int | `Value { kind: U64 / I64, .. }` |
| 2 / 3 | byte string / text string | `Value { kind: Bytes / String, .. }` |
| 4 | array | `SeqBegin { count }` / `SeqEnd` |
| 5 | map | `StructBegin` 或 `MapBegin`（取决于 parser 的动作） |
| 7 | false / true / null / float | `Value { .. }` / `Null` |

实现顺序（与 `mp_denco/src/message/` 的文件结构对应）：

1. **错误类型**：`CborMessageDecodeError`（`read` / `sum` 偏移）与
   `CborMessageEncodeError`，都实现 `TrDecodeError` / `TrEncodeError`；
2. **token 层**：`CborDecodeState` 保存容器栈、字段/元素状态、累计偏移；一个
   `cbor_head_` 解析 major type + 长度（含 indefinite 的 `0x1f`…`0xff`）；
3. **解码产品机**：把 `DecodeAction` 映射成 CBOR 头读取，再 `parser.on_event(...)`：

   ```rust
   impl<P: TrMessageDecoder> TrDecodeMachine for CborMessageDecoder<'_, P> {
       type Error = CborMessageDecodeError;

       fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
           loop {
               match self.state_.action_() {
                   DecodeAction::NeedStructBegin { .. } => {
                       let (count, used) = cbor_map_head_(rx)?; // major type 5
                       self.state_.push_struct_(count);
                       self.emit_(TokenEvent::StructBegin { count: Some(count) }, used)?;
                   }
                   DecodeAction::NeedValue { kind } => {
                       let (event, used) = cbor_value_(rx, kind)?; // major 0-3 / 7
                       self.emit_(event, used)?;
                   }
                   DecodeAction::Done => {
                       return Ok(DecodeMachineStatus::Success { read: 0, sum: self.state_.total_ });
                   }
                   // …NeedSeqBegin / NeedFieldOrEnd / NeedEnumHead 等：与 mp_denco 一一对应
                   _ => return Err(CborMessageDecodeError::unexpected_action_()),
               }
           }
       }
   }
   ```

4. **编码产品机**：`generator_.next()` 拿一个 `EncodeAction`，写出 CBOR 字节，
   再 `generator_.ack(EncodeAck::…)`：

   ```rust
   match self.generator_.next() {
       EncodeAction::WriteStructBegin { count, .. } => {
           let used = cbor_write_map_head_(tx, count)?; // major 5 + 长度
           self.generator_.ack(EncodeAck::StructBegin);
           // 返回 Progress { written: used, needed } 或 Success { written, sum }
       }
       EncodeAction::WriteValue { value, .. } => {
           let used = cbor_write_value_(tx, value)?;
           self.generator_.ack(EncodeAck::Value);
       }
       // …其余动作与 mp_denco 的 bytes 产品机同构
       EncodeAction::Done => { /* Success */ }
   }
   ```

5. **配置与 wrapper**：`CborFormatConfig` 只需先包一个 `MessageConfig`；
   `CborDecoder` / `CborEncoder` 照抄 `JsonDecoder` / `JsonEncoder` 的几十行胶水
   （`machine()` 返回产品机，`try_into_output()` 调 `parser.finish()`）；
6. **用户侧零改动**：`Record::decoder_with_ctx(...)` 不变，`CborDecoder::new(...)`
   之后照常交给任意驱动。

需要特别注意的 CBOR 差异：

- **整数符号**：major 1 是负数（nint），denco 的 `u64` 只接受无符号值——与
  [MATRIX §4 #6](../denco_demo/docs/MATRIX.md) 的 Go `int64` 是同一类问题，需要在
  token 层显式拒绝或由 schema 用 `i64` 承接；
- **indefinite length**（`0x9f`/`0xbf` + `0xff`）：解码要在容器帧里记「未知长度」，
  编码侧可以永远写 definite（除非要 char-by-char 流式）；
- **tag**（major 6，如时间戳 tag 0/1）：denco 没有 ext 抽象，遇到未知 tag 应报
  `UnexpectedToken`，而不是静默跳过。

## 3. TOML：文本格式的取舍

TOML 不是「另一种二进制」，它的语法与能力约束会直接落到配置与错误层——这正好
说明为什么扩展点要放在 token 层，而不是改 derive：

| TOML 事实 | 对 denco 的影响 |
| --- | --- |
| 没有 `null` | `OptionRepr::Null` 不可用，只能 `Absent`（`Option<T>` 靠省略字段表达） |
| 文档根必须是 table | 顶层只能是 struct / map；顶层 `Vec<T>`、标量要报错 |
| 数组元素必须同类型 | `Vec<Kind>`（enum 混合 variant）不能直接映射；H 布局的 `kinds` 需要改用 table 数组或声明不支持 |
| 内建 datetime | denco 无时间类型：映射为字符串，或明确 `UNSUPPORTED` |
| 没有二进制类型 | `Bytes` 字段需要 base64 字符串适配，或声明不支持 |
| 表头顺序与 key path | 解析器要维护「当前表路径」栈，把 `[a.b]` 展开成 `StructBegin` / `FieldKey` 事件 |

实现上，TOML 的产品机与 JSON 同构（文本扫描 + 相同的动作分支），差异集中在：

- **token 层**：行级语法（表头、`key = value`、内联表、数组、字符串转义）；
- **配置**：`OptionRepr` 只能 `Absent`；`UnknownPolicy`/`DuplicatePolicy` 要分别
  决定「多出来的 key」与「重复定义的表」怎么处理；
- **编码顺序**：TOML 要求先写标量 key、再写子表（不能向已定义的表追加）。而
  denco 的 generator 按字段声明顺序流式发动作——如果用户类型把子表声明在标量
  前面，就需要在格式层缓冲/重排，或要求用户把子表放最后。这是 TOML 与
  「sans-io 流式编码」之间真实的摩擦点，必须在文档里写清楚，而不是假装没有。

## 4. 验收：复用现有驱动与 demo 协议

新增格式不需要新的测试框架。`denco_demo` 的协议与判据可以原样复用：

1. 在 `config.rs` 加一个 case（如 `cbor-mapname` / `toml-record`），给出
   `CborFormatConfig` / `TomlFormatConfig`；
2. 用一个现成语言写对端（Python `cbor2` / `tomllib` 即可），沿用
   [`PEER_PROTOCOL.md`](../denco_demo/docs/PEER_PROTOCOL.md) 的 CLI 与证据约定；
3. `run-all.sh --peers python --cases cbor-mapname`——驱动、判定、证据目录全部复用；
4. 只有当该格式的组合**实测通过**，才写进 [`MATRIX.md`](../denco_demo/docs/MATRIX.md)。

这也是「快速实现多种格式」的完整含义：新格式的成本 = 一个 token 层 + 两个产品机 +
一层配置，而**不是**「每个 runtime 再写一遍」「每个语言再对齐一遍」。

---
