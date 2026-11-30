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

## 限制

- 这是 API 形状探针，不是生产实现：
  - JSON 不支持字符串转义、struct 枚举变体；
  - derive 不支持 struct 枚举变体、`flatten`、`with`、`borrow` 等；
  - 单个值按帧缓冲，不做字段级暂停/恢复；
  - 没有性能基准与真实 socket 测试。
- 设计报告见
  [`../dev-notes/2026-12-01-v0.2-sans-io-and-allocator.md`](../dev-notes/2026-12-01-v0.2-sans-io-and-allocator.md)。
