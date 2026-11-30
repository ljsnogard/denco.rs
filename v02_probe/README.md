# `v02_probe`：denco 0.2 设计探针

本目录是一个**独立 workspace**，用来验证 denco 0.2 的 sans-io 核心 trait 与
allocator 设计。它不依赖 `denco` workspace 的 v0.1 crate，也不修改 v0.1 代码。

## 目录

| crate | 内容 |
| --- | --- |
| `core`（`v02_core`） | `Encode` / `Decode` / `Encoder` / `Decoder`、`Input` / `Output`、错误、allocator 投影 |
| `app`（`v02_app`） | MessagePack / JSON 子集、同步/异步驱动、bumpalo/bumplist arena 适配、测试 |
| `derive`（`v02_derive`） | `#[derive(Encode, Decode)]` 探针宏 |

## 运行

```sh
cd v02_probe
cargo test --offline
cargo clippy --offline --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --offline --no-deps
```

需要 nightly（`allocator_ext` / `btreemap_alloc` 等）。

## 端到端编码流水线

`app/src/layered_core.rs` 手写模拟 derive 会生成的内容：

- `UserState`：字段索引 + `U64State` / `StrState` / `U32SliceState` 子状态；
- `FormatEncode` / `MpFormat` / `TokenBuf`：格式层只写完整小 token，不碰 IO；
  `MpFormat::named()` / `MpFormat::positional()` 控制字段名是否写入；
- `EncodeCtx`：格式 + token 缓冲；`step` 从驱动借 `&mut [u8]`；
- `tests/layered_.rs`：1 字节 `std::io`、buffex ring 容量 1、Named/Positional
  两种结构体表示的端到端编码。

## 解码

`app/src/decode_core.rs` 修正了 decode 的三个问题：

- `DecodeStep::Done` 不携带值；`DecodeState::finish()` 返回 `Output` 句柄；
- 格式操作 `NeedMore { consumed }` 可消费部分字节，1 字节 ring 可用；
- `DecodeCtx` 只持有固定字段名 scratch，不保存输入字节流；字符串边解边写目标。

`tests/decode_.rs`：Named/Positional 1 字节解码、`NeedMore.consumed > 0`、
buffex ring 容量 1 异步解码。

## 显式 Step 状态机

`app/src/step_core.rs` 是 sans-io 形状的核心：

```rust
DecodeMachine::step(&mut self, input: &[u8]) -> DecodeStep<T>  // Done / NeedMore
EncodeMachine::step(&mut self, output: &mut [u8]) -> EncodeStep // Done / NeedOutput
```

`tests/step_.rs`：`std::io` 每次 1 字节、buffex ring 容量 1，同一个
`StreamUserEncoder` / `StreamUserDecoder` 完成往返；并手动验证
`NeedMore` → `Done`。

## 1 字节缓冲

整值 `Encode`/`Decode` 的 `Output`/`Input` 是连续窗口，要求缓冲容纳完整值；
它只是快路径，不是 0.2 的唯一核心。`app/src/stream_core.rs` 提供
`ByteWrite`/`ByteRead` + `StreamEncode`/`StreamDecode`，每步只处理 sink/source
接受的片段：

- `tests/stream_.rs`：`std::io` 每次 1 字节、buffex ring 容量 1，二者都完成往返；
- `tests/buffex_.rs`：整值快路径 + buffex 段搬运的对照。

## 同步/异步如何共用核心

- 同步：`to_frame`（核心 `MpEncoder`）→ `write_frame_sync`（`std::io::Write`）；
  `read_frame_sync`（`std::io::Read`）→ `from_frame`（核心 `MpDecoder`）。
- 异步：`to_frame`（同一核心）→ `buffex_tokio_adapt::BuffWrite::write_async`
  借段写出；`BuffRead::read_async` 借段读入 → `from_slice` / `from_frame`
  （同—核心）。

可直接看 [`app/tests/buffex_.rs`](app/tests/buffex_.rs) 与报告 §6.2。
异步驱动测试用 path dev-dependency 引用同级的 `../buffex.rs` 仓库。

## 限制

- 这是 API 形状探针，不是生产实现：
  - JSON 不支持字符串转义、struct 枚举变体；
  - derive 不支持 struct 枚举变体、`flatten`、`with`、`borrow` 等；
  - 单个值按帧缓冲，不做字段级暂停/恢复；
  - 没有性能基准与真实 socket 测试。
- 设计报告见
  [`../dev-notes/2026-12-01-v0.2-sans-io-and-allocator.md`](../dev-notes/2026-12-01-v0.2-sans-io-and-allocator.md)。
