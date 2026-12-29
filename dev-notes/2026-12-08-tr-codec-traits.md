# 用户类型 codec 入口：`TrEncode` / `TrDecode`（定稿于 #14）

> **当前结论**：derive 在生成私有 parser/generator 的同时，为每个 `Encode` /
> `Decode` 类型实现用户类型入口 trait
> `abs_denco::message::TrEncode` / `TrDecode`：
>
> - `TrEncode::encoder_with_ctx(ctx)`：所有 allocator 数量都生成，内部调用同类型的
>   `denco_encoder`（或改名入口）；
> - `TrDecode::decoder_with_ctx(ctx)`：0 个 allocator 参数用 `type Alloc = Global` +
>   `denco_decoder`；1 个 allocator 参数用 `type Alloc = A` + 隐藏 provider 入口，
>   由 `TrDecodeCtx::Provider` 选择 `DefaultProvider` / `ValueProvider`；≥2 个
>   allocator 参数暂不生成。
>
> 两个 trait 只统一“构造机器”，**不改变**生成的状态机、wire、容器子机与 format
> wrapper。`TrEncodeCtx` 只承载 `MessageConfig`；`TrDecodeCtx` 承载配置 + allocator
> provider。没有 `TrDecodeSeed`：ctx 已承担运行期上下文，且输出恒为 `Self`。

## 为什么

- 五类类型（owned / borrow-only / allocator / 带生命周期的 allocator / `&'a str`）
  的字段级动作完全同构，差异只在 parser 构造参数与槽；因此入口 trait 足够表达，
  不需要改状态机。
- serde 需要 `DeserializeSeed` 是因为 `Deserialize` 没有上下文参数；denco 的
  `decoder_with_ctx` 直接接收泛型 ctx，ctx 就是 seed。
- 1 allocator 若直接走 `denco_decoder_in` 会强制 `A: Clone`，使
  `A: Default + !Clone` 类型不实现 `TrDecode`；用 provider 抽象同时覆盖
  `Default` / `Clone`，且 impl 本身不加 allocator bound。
- `TrEncodeCtx::message_config` 按值返回 `MessageConfig`（Copy）；若把 ctx 做成
  `&MessageConfig`，generator 的 RPITIT opaque 类型会捕获 ctx 借用（探针复现
  E0597）。

## 边界

- ≥2 个 allocator 参数：本次不生成 `TrDecode`（一个 `Alloc` / `Provider` 无法表达
  两个 arena）；`TrEncode` 不受影响。
- 泛型用户类型（`Wrapper<T: TrDecode>` 的 derive）另开 issue；`TrDecode` 是前置，
  但 derive 还要支持非 allocator 类型参数与子 ctx 复制。
- `U16OrStr<S>` 的 leaf / string payload trait 另开 issue，不用本 trait 硬套。
- `AllocProvider` 从 `message::__alloc` 提升为公开路径
  `message::AllocProvider`；`__alloc` 保留给生成物兼容。

## 验证

- `crates/denco_macro/tests/tr_codec_.rs`：0/1 allocator、`ValueProvider(&Bump)`、
  `DefaultProvider(DefaultOnlyAlloc)`、`&'a str` 借用、改名入口、enum、2 allocator
  编码、trait vs inherent wire 字节一致。
- `crates/abs_denco/src/message/codec_.rs` 单元测试与 doctest 覆盖 ctx 构造器。
- 既有 `cargo test --workspace` / clippy / doc 保持全绿。

相关：issue [#14](https://github.com/ljsnogard/denco.rs/issues/14)、PR [#15](https://github.com/ljsnogard/denco.rs/pull/15)；
实现见 `crates/abs_denco/src/message/codec_.rs` 与 `crates/denco_macro/src/{decode_,encode_}.rs`。
