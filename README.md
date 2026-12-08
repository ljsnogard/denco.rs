# denco

> **同一台 sans-io 状态机，同步与异步共用；新增一种 wire，只需要实现它的 token 层。**

denco 是 Rust 的 JSON / MessagePack 编解码框架。它把「解析状态」从 IO 里剥出来：
derive 给你的类型生成一台**与 IO 无关的状态机**，再由驱动层把它接到阻塞 `std::io`、
内存切片、tokio、smol 或 compio 上——**状态机不换，只换宿主**。同一台状态机由一份
`MessageConfig` 描述 wire：JSON 还是 MessagePack、MapName 还是 Array、enum 用哪种
标签、`None` 写 `null` 还是省略，全部是配置，不是新类型、也不是新实现。

仓库里的 [`denco_demo/`](denco_demo/) 把它跑成了可复现的证据：七种语言的协议对端
× 四种驱动 × 四个 case，112 条 UDS 互操作全部 PASS；加上 stdio 对照与自检共
**118 PASS / 0 FAIL / 1 SKIP**（唯一 SKIP 是 sync 驱动无取消令牌的按设计项，见
[`MATRIX.md`](denco_demo/docs/MATRIX.md)）。

开发中（crate 版本 `0.1.0`，未发布）。核心 `no_std`；tokio / smol / compio / buffex
驱动需要 nightly。

---

## 1. 一台状态机，五种宿主

先看「不同」和「相同」分别在哪里——**四个设备是四种类型，四个 decoder 是同一种
类型**：

```rust
use std::alloc::Global;

use abs_denco::de::TrDecoder;
use abs_denco::driver::{
    buffex::{self, XtBuffReadDecode as _},
    compio::XtReadDecode as _,
    sync::XtReadDecode as _,
    tokio::XtReadDecode as _,
};
use abs_denco::message::{DecodeCtx, TrDecode};
use denco_macro::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonFormatConfig};

// ① 用户类型：derive 出编码 / 解码两台状态机，wire 由配置决定。
#[derive(Clone, Debug, PartialEq, Encode, Decode)]
struct Record {
    id: u64,
    name: String,
    active: bool,
    score: f64,
    tags: Vec<String>,
    meta: Meta,
    note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Encode, Decode)]
struct Meta {
    lang: String,
    weight: u64,
}

// ② 唯一的一台状态机 + 格式 wrapper。
//    下面四行驱动的第一个实参，都是这个函数返回的同一个类型：
//    JsonDecoder<impl TrMessageDecoder<Output = Record>>
fn decoder_for(cfg: JsonFormatConfig) -> impl TrDecoder<Record, Output = Record> {
    let parser = Record::decoder_with_ctx(DecodeCtx::<Global, _>::default_alloc(cfg.message));
    JsonDecoder::new(parser, cfg) // wrapper 持有解码状态与配置，暴露成驱动可用的 TrDecoder
}

// ③ 四个设备：类型完全不同（由调用方按各自的库/runtime 准备好）。
async fn roundtrip(
    mut file:     std::fs::File,
    mut slices:   buffex::SliceBuffRead<'_, u8>,
    mut tokio_r:  tokio::net::unix::OwnedReadHalf,
    mut compio_r: compio::net::UnixStream,
    cfg: JsonFormatConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut win = [0u8; 8192];

    // ④ 同一台状态机，四种驱动：相同的只有第一个实参，其余（设备 / trait / 窗口）全不同。
    let got: Record = file.decode(decoder_for(cfg), &mut win)?;
    let got: Record = slices.decode_async(decoder_for(cfg)).await?;
    let got: Record = tokio_r.decode_async(decoder_for(cfg), &mut win).await?;
    let got: Record = compio_r.decode_async(decoder_for(cfg), vec![0u8; 8192]).await?;

    let _ = (got,);
    Ok(())
}
```

为什么这件事值得单列：

- **没有 per-runtime 的 parser**。`tokio` 版本没有一份「tokio 专用 JSON 解析器」，
  `compio` 也没有；四行共享的 `decoder_for(cfg)` 是同一台状态机。换 runtime 时，
  用户的模型、derive、配置一行不改。
- **设备侧才是差异**。`std::io::Read`、`abs_buff`、`tokio::io::AsyncRead`、
  `compio::io::AsyncRead` 互不兼容，驱动层用四个扩展 trait 把它们各自接到同一台
  状态机上；窗口缓冲属于设备侧契约（`sync`/`tokio` 传 `&mut [u8]`，`buffex`
  由设备借出，`compio` 按值传 `IoBufMut`）。
- **parser 不知道 IO，也不知道窗口**。驱动只做「借窗口 → `feed` → 按
  `Status { read, sum }` 提交/继续」；错误偏移由驱动累计，parser 只处理语义 token。
- **没有 `Clone`、没有隐藏状态**。每处理一条消息重建一次 decoder（按值 move），
  错误偏移不会残留到下一条消息。

| 后端 | 设备 | runtime | 取消 | 收尾 |
| --- | --- | --- | --- | --- |
| `driver::sync` | `std::io::Read` / `Write` | 无 | 无令牌（靠设备超时/信号） | `flush`，不 close |
| `driver::buffex` | `abs_buff::TrBuffRead` / `TrBuffWrite`（no_std） | 任意执行器 | `.may_cancel_with(token)` | 用户对 `TrBuffFlush` 决定 |
| `driver::tokio` | `tokio::io::AsyncRead` / `AsyncWrite` | tokio | 同上 | `encode_close_async` = flush + shutdown |
| `driver::smol` | `futures_lite::io::AsyncRead` / `AsyncWrite` | 任意执行器 | 同上 | 同上（`close`） |
| `driver::compio` | `compio::io::AsyncRead` / `AsyncWrite` | compio | 同上 | 同上（`shutdown`） |

如果没有这一层，同样一条消息通常要写三套东西：同步的 `from_reader`、某个异步
runtime 的流式解码、以及切片/内存设备上的手写解析——三套错误类型、三套偏移语义。
denco 把「状态」抽出来，只留下「设备适配」这一件真正与 runtime 相关的事。

---

## 2. 配置即 wire

换一种 wire，不需要换类型、不需要换 derive、更不需要换驱动——只换一份配置：

```rust
// denco_demo/src/config.rs：case → wire 的唯一映射，编码/解码共用同一份
fn config_for_(case: Case) -> DencoConfig {
    match case {
        Case::JsonNull => DencoConfig::Json(JsonFormatConfig::new(MessageConfig {
            order: OrderPolicy::Any,
            unknown: UnknownPolicy::Error,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Null,
        })),
        Case::MpMapName => DencoConfig::Mp(
            MpFormatConfig::map_name_default().with_option_repr(OptionRepr::Null),
        ),
        Case::MpArray => DencoConfig::Mp(MpFormatConfig::array_default()),
        Case::MpEnumH => DencoConfig::Mp(
            MpFormatConfig::map_name_default()
                .with_option_repr(OptionRepr::Null)
                .with_enum_repr(MpEnumRepr::external_name()),
        ),
    }
}
```

| case | wire 形态 |
| --- | --- |
| `json-null` | JSON object；未知字段/重复 key 报错，`None → null` |
| `mp-mapname` | MP struct = str-key map（对齐 `rmp_serde::to_vec_named`） |
| `mp-array` | MP struct = 位置数组（对齐 `rmp_serde::to_vec`） |
| `mp-enum-h` | MP enum = 外部标签 H（unit 裸名 / payload 单 entry map） |

四个分支、同一种用户类型、同一台状态机。`denco_demo` 用七种语言的对端验证了这四
种 wire 的互通性（每种语言只承诺语义，只有 Rust `rmp-serde` 承诺字节一致），
详见 [`MATRIX.md`](denco_demo/docs/MATRIX.md)。

---

## 3. 扩展：新增 CBOR 与 TOML

> 当前仓库只实现 JSON 与 MessagePack；本节是**扩展指南**，不是已完成的功能。
> 目标：说明新增一种格式时，哪些东西必须写、哪些东西一行都不用改。

### 3.1 扩展点只有三层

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
  [`TokenEvent`](abs_denco/src/message/primitives_.rs)（`StructBegin` /
  `SeqBegin` / `FieldKey` / `Value` / `Null` / `VariantName` …），把
  `DecodeAction` 翻译成「下一次读什么」；编码侧把 `EncodeAction` 写成字节，
  再用 `EncodeAck` 推进 generator。
- **驱动层与 wrapper**：驱动只认 `TrDecoder` / `TrEncoder`，所以 `sync` /
  `buffex` / `tokio` / `smol` / `compio` **一行不用改**；wrapper 是 20 行左右的
  固定胶水（持有 parser、状态、配置，实现 `TrDecoder<P::Output>`）。

### 3.2 CBOR：与 MessagePack 同构的 token 层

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
  [MATRIX §4 #6](denco_demo/docs/MATRIX.md) 的 Go `int64` 是同一类问题，需要在
  token 层显式拒绝或由 schema 用 `i64` 承接；
- **indefinite length**（`0x9f`/`0xbf` + `0xff`）：解码要在容器帧里记「未知长度」，
  编码侧可以永远写 definite（除非要 char-by-char 流式）；
- **tag**（major 6，如时间戳 tag 0/1）：denco 没有 ext 抽象，遇到未知 tag 应报
  `UnexpectedToken`，而不是静默跳过。

### 3.3 TOML：文本格式的取舍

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

### 3.4 验收：复用现有驱动与 demo 协议

新增格式不需要新的测试框架。`denco_demo` 的协议与判据可以原样复用：

1. 在 `config.rs` 加一个 case（如 `cbor-mapname` / `toml-record`），给出
   `CborFormatConfig` / `TomlFormatConfig`；
2. 用一个现成语言写对端（Python `cbor2` / `tomllib` 即可），沿用
   [`PEER_PROTOCOL.md`](denco_demo/docs/PEER_PROTOCOL.md) 的 CLI 与证据约定；
3. `run-all.sh --peers python --cases cbor-mapname`——驱动、判定、证据目录全部复用；
4. 只有当该格式的组合**实测通过**，才写进 [`MATRIX.md`](denco_demo/docs/MATRIX.md)。

这也是「快速实现多种格式」的完整含义：新格式的成本 = 一个 token 层 + 两个产品机 +
一层配置，而**不是**「每个 runtime 再写一遍」「每个语言再对齐一遍」。

---

## 4. 快速开始

```bash
# 默认构建：不拉任何驱动依赖（workspace 基线与 test target 数不变）
cargo build --workspace
cargo test --workspace

# 跑 demo 的完整互操作矩阵（需要 nightly；先构建 driver feature 与各语言 peer）
denco_demo/scripts/run-all.sh --all-peers
```

单个 Rust 进程调试：

```bash
# 在 denco 仓库根执行
T=$(mktemp -d /tmp/denco-demo-XXXXXX)
.tmp/target-demo/debug/demo_tokio --role server --transport uds \
    --path "$T/uds.sock" --case mp-array
.tmp/target-demo/debug/peer_rmp_serde --role client --transport uds \
    --path "$T/uds.sock" --case mp-array --evidence "$T"
rm -rf "$T"
```

---

## 5. 能力与边界

**能做的**

- JSON 与 MessagePack 的 struct / 容器 / enum；`MapName`、`Array`、`MapTag`、
  `NameArray`、`IndexMin`、H 等布局与表示；
- 未知字段 / 重复 key / 字段顺序 / `Option` 表示全部可配置；
- 同一份用户类型同时产出 JSON 与 MP 的编解码状态机；
- 同步、内存设备、tokio、smol、compio 五种宿主；异步路径逐 await 点可取消；
- 解码可借用输入（零拷贝字符串）或按 allocator 分配（`Global` / arena）。

**明确不做 / 不承诺**

- CBOR / TOML **尚未实现**；§3 是扩展指南，不是现状；
- 128 位整数、JSON bytes、时间 / ext、NaN / Inf：跨语言不承诺（见 MATRIX §4）；
- 非 Rust 对端只承诺语义（SEMANTIC），不承诺字节一致；
- UDS 协议以 Linux 为准，Windows 命名管道未做；
- tokio / smol / compio / buffex 驱动需要 nightly（`gen_mcf2` 生成物），
  `driver-std` 不需要；
- `MapTag`（FNV 整数 key 的 denco 私有布局）没有库的默认对应，跨语言矩阵未覆盖；
- git 依赖（`abs_buff` / `cancel_rs`）意味着驱动 feature 暂不能发布到 crates.io。

---

## 6. 文档

- [`dev-notes/README.md`](dev-notes/README.md)：设计摘要索引与 GitHub issue 约定
  （设计讨论走 issue，dev-notes 只留稳定结论）；
- [`denco_demo/README.md`](denco_demo/README.md)：demo 的构建、驱动与验收；
- [`denco_demo/docs/PEER_PROTOCOL.md`](denco_demo/docs/PEER_PROTOCOL.md)：对端 CLI、
  UDS 时序、EOF 边界与证据约定；
- [`denco_demo/docs/MATRIX.md`](denco_demo/docs/MATRIX.md)：case × 对端 × 驱动的
  判据矩阵与不兼容项。

## License

AGPL-3.0-or-later，见 [`LICENSE`](LICENSE)。
