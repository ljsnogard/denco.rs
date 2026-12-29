# denco

> **把序列化从 IO 里解放出来：一个类型只生成一台 sans-io 状态机，同步、异步、内存与任何 wire 格式共用它。**

传统序列化框架通常沿着「格式 × 运行时」把代码焊死：同步读 `std::io::Read` 写一套，tokio 异步流写一套，完成式 IO（io_uring / compio）又得重写一套；每加一种格式或换一个执行器，解析状态和缓冲逻辑都要跟着复制。

`denco` 的做法相反——**它不是给你的类型实现“读写函数”，而是给你的类型生成一台与 IO、缓冲区和 wire 格式完全解耦的纯状态机**。

---

## 一眼看懂：三层正交解耦

```text
  你的类型 (Struct / Enum / 内置叶子)
      │  TrEncode / TrDecode          ── 统一入口，编译期锁定源值类型 T
      ▼
  消息层状态机 (TrMessageEncoder / TrMessageDecoder)
      │  只说语义：StructBegin / FieldKey / Value / NeedValueOneOf …
      │  不碰字节、不碰窗口、不碰 IO、不知道自己跑在同步还是异步里
      ▼
  格式产品机 (mp_denco / json_denco / 你扩展的 CBOR, BSON, …)
      │  把语义动作翻译成具体 wire 字节；用 wrapper 打包为 TrEncoder<T> / TrDecoder<T>
      │  只依赖 feed(&[u8]) / feed(&mut [u8])，即使 1 字节窗口也能流式推进
      ▼
  驱动层 (driver::{sync, buffex, tokio, smol, compio})
      │  只负责「向设备借缓冲 → feed 状态机 → 按精确字节提交」
      ▼
  任意设备 (File / TcpStream / UnixStream / RingBuffer / &[u8])
```

这种分层带来三个直接的结果：

1. **同一台状态机，换设备不换代码**：`std::io`、`abs_buff`（`no_std` + 可取消）、`tokio`、`smol`、`compio` 五种驱动共用完全相同的状态机与格式层，甚至 1 字节的流式窗口也能无损跑通。
2. **同一台状态机，换 wire 只换配置**：JSON 还是 MessagePack、struct 用 `MapName` / `MapTag` / `Array`、enum 用外部标签还是数组包裹、`Option::None` 写 `null` 还是省略，全是配置，不是新类型也不是新 derive。
3. **新增一种格式，只需写最薄的那一层**：不需要碰 derive、不需要碰五种驱动、不需要改用户类型；只要写一个 token 层和一对产品机，新格式就能立刻运行在全部运行时之上。

---

## 1. SANS-IO：一台状态机，五种驱动

先看解码侧。只要你的类型派生了 `Encode` / `Decode`（或者本身就是内置叶子类型 `u8..=u128`、`&str`、`String`、`Vec<u8, A>`、`abs_str::String<A>` 等），就拥有统一入口 `TrEncode` / `TrDecode`：

```rust
use alloc::alloc::Global;
use abs_denco::{TrDecode, TrEncode, message::DecodeCtx};
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};

#[derive(Encode, Decode)]
struct Record {
    id: u64,
    name: String,
    note: Option<String>,
}

fn decoder_for(cfg: JsonFormatConfig) -> impl abs_denco::de::TrDecoder<Record, Output = Record> {
    let parser = Record::decoder_with_ctx(DecodeCtx::<Global, _>::default_alloc(cfg.message));
    JsonDecoder::new(parser, cfg)
}
```

然后把**这同一台状态机**交给任意同步或异步设备：

```rust
let mut win = [0u8; 8192];
let wire: &[u8] = br#"{"id":42,"name":"denco"}"#;

// ① 同步阻塞 IO（std::io）
let mut file = std::fs::File::open("record.json")?;
let got: Record = file.decode(decoder_for(cfg), &mut win)?;

// ② no_std 内存/环形缓冲区（buffex，支持逐 await 点取消）
let mut slices = buffex::SliceBuffRead::new(wire);
let got: Record = slices.decode_async(decoder_for(cfg)).await?;

// ③ tokio 异步流
let got: Record = tokio_reader.decode_async(decoder_for(cfg), &mut win).await?;

// ④ smol / futures-lite 异步流
let got: Record = smol_reader.decode_async(decoder_for(cfg), &mut win).await?;

// ⑤ compio 完成式 IO（窗口按值移交 IoBufMut）
let got: Record = compio_reader.decode_async(decoder_for(cfg), vec![0u8; 8192]).await?;
```

编码侧同样简洁且**编译期类型安全**——`TrMessageEncoder<'v>` 通过关联类型 `type Value: ?Sized` 携带源值类型，`JsonEncoder<G>` / `MpEncoder<G>` 只实现 `TrEncoder<G::Value>`：

```rust
use abs_denco::message::TrEncodeExt;

fn encode_any<T: TrEncode>(value: &T, cfg: JsonFormatConfig, writer: &mut impl std::io::Write) {
    let generator = value.encoder_with_ctx(cfg.message); // impl TrMessageEncoder<'_, Value = T>
    let mut encoder = JsonEncoder::new(generator, cfg);  // 只实现 TrEncoder<T>
    let mut win = [0u8; 8192];
    // 无需 turbofish；若显式标错目标类型（例如当成 TrEncoder<()>），编译期直接报 E0277
    let _written = writer.encode(&mut encoder, &mut win).unwrap();
}
```

内置叶子与派生类型共用同一条 `TrEncode` / `TrDecode` 入口，手写自定义协议前缀或混合线格式时，不再需要手写 `U16Gen` / `StrParser` 之类的重复状态机，也不必担心手选机器与源值类型漂移。

### 五种驱动一览

| 驱动 | 设备契约 | 运行时 | 取消方式 | 收尾语义 |
| --- | --- | --- | --- | --- |
| `driver::sync` | `std::io::{Read, Write}` | 无 | 设备超时 / 信号 | `flush`，不 close |
| `driver::buffex` | `abs_buff::{TrBuffRead, TrBuffWrite}`（`no_std`） | 任意 | `.may_cancel_with(token)` | 由调用方对 `TrBuffFlush` 决定 |
| `driver::tokio` | `tokio::io::{AsyncRead, AsyncWrite}` | tokio | drop future | `encode_close_async` = flush + shutdown |
| `driver::smol` | `futures_lite::io::{AsyncRead, AsyncWrite}` | 任意 | drop future | 同上（`close`） |
| `driver::compio` | `compio::io::{AsyncRead, AsyncWrite}` | compio | drop future | 同上（`shutdown`） |

> **为什么没有隐藏状态？** 每次编解码按值消费一次状态机，驱动按 `feed` 返回的精确字节数推进窗口并累计绝对偏移；错误不会残留到下一条消息。

---

## 2. 一份类型，多种 Wire：配置即协议

无需修改数据结构、不需要写第二份 derive，只换一份格式配置即可在多种线格式间切换：

```rust
// 同一份 Record，四种 wire 形态：
let json_null  = JsonFormatConfig::compact_default(); // JSON 对象，None → null
let mp_named   = MpFormatConfig::map_name_default().with_option_repr(OptionRepr::Null);
let mp_array   = MpFormatConfig::array_default();     // 位置数组（对齐 rmp_serde::to_vec）
let mp_enum_h  = MpFormatConfig::map_name_default()
    .with_option_repr(OptionRepr::Null)
    .with_enum_repr(MpEnumRepr::external_name());     // 外部标签 enum
```

仓库自带的 [`crates/denco_demo/`](crates/denco_demo/) 用七种语言（Rust / Python / Go / Java / C++ / TypeScript / C#）× 四种驱动 × 四种 wire case 跑通了跨语言 UDS 互操作矩阵：**116 PASS / 0 FAIL / 3 SKIP**（3 个 SKIP 为无取消令牌驱动的取消自检），详见 [`MATRIX.md`](crates/denco_demo/docs/MATRIX.md)。

---

## 3. 扩展新格式：给开发者与 AI 的邀请

在 `denco` 的世界里，**格式 crate 是一件边界极其清晰的组件**：

- `abs_denco::message` 已经定义好封闭且穷尽的语义原语（17 种 `TokenKind`、`TokenEvent`、`DecodeAction`、`EncodeAction`、`EncodeAck`）；
- 你的格式 crate 只需要把「字节流 ↔ 语义事件/动作」翻译清楚，再用 ~30 行 wrapper 包装成 `TrDecoder<P::Output>` / `TrEncoder<G::Value>`；
- 完成后，所有已有的 `#[derive(Encode, Decode)]` 类型、内置叶子类型、arena 分配策略、以及 5 种同步/异步驱动都会**自动支持你的新格式**。

无论你是人类开发者，还是准备为 `denco` 实现 CBOR / BSON / TOML / Postcard / FlexBuffers 的 AI 助手，请阅读完整的扩展指南：

- **[打造一种新格式：denco 扩展指南（含 CBOR / TOML 实例与 AI 实现清单）](docs/adding-a-format.md)**

---

## 4. 能力版图与当前边界

### 核心能力

- **状态机派生（`denco-derive`）**：具名 struct、enum（unit / newtype / tuple / struct variant）、任意深度嵌套容器（`Vec` / `VecDeque` / `LinkedList` / `BinaryHeap` / `BTreeSet` / `HashSet` / `BTreeMap` / `HashMap` / `[T; N]` / `Box` / `Rc` / `Arc`）、`where` 子句与泛型委托字段、`PhantomData` 自动跳过；
- **叶子级无 tag 联合**：eligible 的叶子 enum 默认自动 untagged（`TokenKindMask` + `NeedValueOneOf`），整数重叠按值收敛、零回溯、零缓冲，且可作为自由 map 的自定义 key（`TrMapKey`）；
- **内置叶子全覆盖**：15 种原始标量、`&str`、`&[u8]`、`alloc::string::String`、`Vec<u8, A>` 与 `abs_str::String<A>`（`str_alloc` feature）均直接实现 `TrEncode` / `TrDecode`；
- **Allocator 与 Arena 友好**：核心 `no_std` + `alloc`，支持 `DefaultProvider` / `ValueProvider(&Arena)` 与 `&'a str` / `&'a [T]` arena 借用输出，也支持零拷贝借用解码（`TrBorrowingDecoder`）；
- **结构化类型指纹（`type-id` feature）**：可选的 32/64/128 位稳定线格式指纹（FNV-1a / Murmur3）。
- **v0.3 目标类型 codec 与适配器**：`TrEncode<T>` / `TrDecode<T>`（默认 `T = Self`）；
  `#[denco(as / encode_as / decode_as = ...)]`（`_` = `Same`）统一 trait 工厂；
  `DisplayFromStr` / `FromInto` / `TryFromInto` / `Hex` / `Base64` / `Check` 与
  `Option` / `Vec` / `BTreeMap` / `BTreeSet` / 数组 / tuple 组合器；`initial_value` 与
  `#[denco(default)]` 缺省优先级；owned 编码值（`EncodeValue`）支持临时字符串/字节串；
- **动态层（`dynamic` feature，默认关闭）**：`Value<A>`、`DecodeAny`、`Recording<A>`
  捕获/重放、`Extension` 原子（编码降级 fallback）、`Layer`/`Limits`、错误路径/位置
  附件，以及 `PickFirst` / `OneOrMany` / `DefaultOnError` / `VecSkipError` 回溯适配器。

### 当前边界

- **工具链**：仓库默认工具链为 nightly（[`rust-toolchain.toml`](rust-toolchain.toml)，测试与 `driver-buffex` 等异步特性需要）；默认 feature 的库构建支持 stable（`cargo +stable build --workspace`）。
- **跨语言边界**：128 位整数、JSON bytes、时间/ext、NaN/Inf 不承诺跨语言互操作；非 Rust 对端承诺语义等价（详见 [`MATRIX.md`](crates/denco_demo/docs/MATRIX.md)）。
- **尚未发布到 crates.io**：当前版本 `0.1.0`，驱动层使用 git 依赖（`abs_buff` / `cancel_rs`）。
- **v0.3 迁移与边界**：`crates/denco_macro` 冻结为 v0.2 legacy 并移出 v0.3 workspace；
  第一方 v0.3 crates 使用 `crates/denco-derive`（导入名 `denco_derive`）。迁移要点、
  `dynamic` feature 与已知边界见 [`docs/migration-v0.3.md`](docs/migration-v0.3.md)。

---

## 5. 快速开始

```bash
# 默认工具链（nightly）：全量构建与测试
cargo build --workspace
cargo test --workspace

# stable 构建校验（默认 feature，不含 driver）
cargo +stable build --workspace

# 运行跨语言互操作矩阵（需先构建各语言 peer）
crates/denco_demo/scripts/run-all.sh --all-peers
```

---

## 6. 延伸阅读

正式 crate 源码位于 [`crates/`](crates/)；可复现的设计实验位于
[`dev-notes/experiments/`](dev-notes/experiments/README.md)（独立 workspace，不参与
正式构建）。

| 文档 | 内容 |
| --- | --- |
| [`docs/adding-a-format.md`](docs/adding-a-format.md) | 为 `denco` 实现新格式的架构导览、协议契约与实现清单 |
| [`crates/abs_denco/README.md`](crates/abs_denco/README.md) | 抽象层 trait、驱动层与 `type-id` 详解 |
| [`crates/denco-derive/src/lib.rs`](crates/denco-derive/src/lib.rs) | v0.3 derive 宏属性（`as`/`encode_as`/`decode_as`、泛型与 allocator 规则）；v0.2 `crates/denco_macro/` 已冻结为 legacy |
| [`docs/migration-v0.3.md`](docs/migration-v0.3.md) | v0.2 → v0.3 迁移指南、`dynamic` feature 与已知边界 |
| [`scripts/verify-v0.3.sh`](scripts/verify-v0.3.sh) | v0.3 验证矩阵（测试/clippy/doc/stable/no_std/五驱动/dynamic/demo） |
| [`crates/denco_demo/README.md`](crates/denco_demo/README.md) | 多语言互操作 demo 构建与运行指南 |
| [`crates/denco_demo/docs/MATRIX.md`](crates/denco_demo/docs/MATRIX.md) | case × 对端 × 驱动互操作判据矩阵 |
| [`dev-notes/experiments/README.md`](dev-notes/experiments/README.md) | 可复现设计实验与运行方式（不参与 workspace） |
| [`dev-notes/README.md`](dev-notes/README.md) | 架构决策摘要与 GitHub Issue 索引 |

## License

AGPL-3.0-or-later，详见 [`LICENSE`](LICENSE)。
