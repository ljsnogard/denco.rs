# 从 v0.2 迁移到 v0.3

v0.3 是一次有意的 breaking 版本：trait 从「目标即 `Self`」扩展为**目标类型参数化**，
并新增静态适配器、缺省值、owned 编码输出、动态层/自由回溯、Layer 与错误附件。本文
给出迁移步骤、feature 与已知边界；设计定稿见 GitHub issue
[#28](https://github.com/ljsnogard/denco.rs/issues/28)、
[#29](https://github.com/ljsnogard/denco.rs/issues/29)、
[#30](https://github.com/ljsnogard/denco.rs/issues/30)。

## 1. derive crate：`denco_macro` → `denco-derive`

- `crates/denco_macro` 冻结为 v0.2 legacy，**不再修改**且不参与 v0.3 workspace 构建
  （根 `Cargo.toml` `exclude = ["crates/denco_macro"]`；需要旧行为请使用
  `dev/v0.2.0` 分支）。
- 新增独立 crate `crates/denco-derive`：package `denco-derive`，Rust 导入名
  `denco_derive`。所有第一方 crate（`json_denco` / `mp_denco` / `denco_demo`）与测试
  已迁移。

```toml
# Cargo.toml
denco-derive = { path = "../denco-derive" } # 或 crates.io 发布后的版本
```

```rust
use denco_derive::{Decode, Encode};
```

derive 名仍为 `Encode` / `Decode`；显式类型指纹 `TrHasTypeId` 仍由
`denco-derive/type-id` + `abs_denco/type-id` 同时开启。旧 `#[denco(...)]` 属性
（`tag_width` / `tag` / `rename` / `alias` / `default` / `skip` / `tagged` /
`untagged` / `decoder` / `encoder`）语义不变。

## 2. trait 入口迁移

```rust
// v0.2
let generator = value.encoder_with_ctx(config.message);
let parser = Sample::decoder_with_ctx(ctx);

// v0.3：目标类型参数化 trait；method 调用需要 TrEncodeExt
use abs_denco::message::TrEncodeExt;
let generator = value.encoder_with_ctx(config.message);
let parser = Sample::decoder_with_ctx(ctx); // 自身目标默认 T = Self，写法不变
```

- `impl TrEncode for Foo` / `impl TrDecode for Foo` 仍表示 `Foo` 的自身实现。
- 适配器写 `impl TrEncode<Target> for Adapter` / `impl TrDecode<Target> for Adapter`，
  并在字段位置配合 `AdapterDecode<Outer, Target>` 声明子上下文投影
  （Global 或同 allocator）。
- `TrDecodeCtx` 现在以 `Clone` 为 supertrait；自定义上下文需实现 `Clone`。
- `TrDecode::initial_value` 新增，默认 `None`。

## 3. 编码动作与 owned 编码值

- `EncodeAction` 的 value/key 字段由 `ValueRef<'v>` 改为 `EncodeValue<'v>`：除借用
  标量/`&str`/`&[u8]`/`Null` 外，新增 `OwnedString(String)` / `OwnedBytes(Vec<u8>)`，
  供 `DisplayFromStr` / `FromInto` 等适配器把临时数据跨 `feed` 持有。
- `EncodeAction` 不再 `Copy`（保留 `Clone`）；模式匹配/复用动作时按需 `clone`。
- 新增 `EncodeAction::Fail(TrMessageError)`：generator 侧错误通道。
- `TrMapKey::key_ref()` 返回 `(TokenKind, EncodeValue<'_>)`。

## 4. 错误模型与附件

- `TrMessageError` 从封闭枚举改为 `Copy` 结构体 + 关联常量：`TrMessageError::MissingField`
  等旧写法继续有效；新增 `TrMessageErrorKind`（可用 `kind()` 取回带载荷种类，例如
  `ValidationFailed(&'static str)`）。
- 新构造器：`TrMessageError::validation_failed`、`limit_exceeded`、`unsupported`。
- 新增 `ErrorAttachment` / `ErrorPath` / `PathSegment`：路径、源位置、校验消息与回溯
  候选错误。`with_attachment` 在错误路径一次性固定为 `&'static`（保持 `Copy`）；
  `PartialEq` 只比较语义种类。格式错误类型新增 `attachment()` 访问器透传附件。
- 格式编码错误种类新增 `Message(TrMessageError)`。

## 5. 静态适配器与缺省值

```rust
use abs_denco::message::adapters::{Check, DisplayFromStr, FromInto, Hex, Validate};
use abs_denco::message::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy};

#[derive(Encode, Decode)]
struct Config {
    #[denco(as = DisplayFromStr)]
    listen: std::net::IpAddr,
    #[denco(as = Option<DisplayFromStr>)]
    upstream: Option<std::net::IpAddr>,
    #[denco(as = Vec<Hex>)] // Vec 为 abs_denco::adapters::Vec（newtype，见下）
    blob: Vec<Vec<u8>>,
    #[denco(as = BTreeMap<_, Vec<DisplayFromStr>>)]
    endpoints: std::collections::BTreeMap<String, Vec<std::net::IpAddr>>,
    #[denco(default)]
    retries: u32,
}
```

- `#[denco(as = A)]` 双向；`#[denco(encode_as = A)]` / `#[denco(decode_as = A)]`
  单向。适配器可用于具名 struct 字段、enum payload（newtype/tuple/struct variant
  字段）与整个类型（类型级属性转发到适配器）。
- 属性里的 `_` 解析为 `abs_denco::message::adapters::Same`（使用目标类型自身 codec）。
- 容器适配器位于 `abs_denco::adapters`（`message::adapters` 的 re-export）：
  `Vec<A>` 等冲突名使用 newtype，需要在属性作用域导入（如
  `use abs_denco::adapters::Vec;`）；`Option<A>`、`BTreeMap<Same, V>`、`BTreeSet<A>`
  直接使用 core/alloc 类型。
- 缺省优先级：`#[denco(default)]` > codec `initial_value(&ctx)` > `MissingField`；
  显式 null 不触发 initial；固定顺序（MP Array）字段始终在场。
- 适配器作为 map key 本轮仅支持 `Same`（目标 key 类型实现 `TrMapKey`；内置整数族、
  `alloc::string::String` 与 `abs_str::String<Global>` 已实现）。
- **手写 codec 类型作为字段**：普通字段位置仍沿用 derive 的嵌套用户类型入口
  （调用目标的 inherent `denco_encoder` / `denco_decoder` / `__denco_decoder_in_`）。
  手写 codec 类型（例如 `Value<A>` / `Recording<A>` 已内置这些入口）可以：
  1. 实现同名 inherent 入口；或
  2. 字段写 `#[denco(as = Same)]`（或 `encode_as`/`decode_as` 单侧——未指定方向对
     用户类型自动回退 `Same`），经 trait 工厂委托 `TrEncode`/`TrDecode`。
- **wire 元数据**：静态 untagged 叶子枚举与自定义 map key 仍依赖
  `TokenKindMask` / `TrMapKey::KINDS` + `ElemKind`；本轮未单独引入通用适配器 wire
  元数据 trait，缺少静态元数据的多形状场景由记录值回溯（`PickFirst` 等）承担。

## 6. 动态层 / 回溯适配器 / Layer（可选 `dynamic` feature）

`abs_denco` 默认不启用动态层；需要时开启 `dynamic` feature（JSON/MP crate 各自
转发同名 feature）：

```toml
abs_denco = { path = "...", features = ["dynamic"] }
json_denco = { path = "...", features = ["dynamic"] }
```

- 协议新增 `DecodeAction::{NeedAny, NeedAnyElemOrEnd, NeedAnyEntryOrEnd}` 与
  `TokenEvent::SourceSpan`（无条件存在；typed 生成物只机械转发）。
- `abs_denco::dynamic` 提供：
  - `Value<A>`（`TrDecode`/`TrEncode`，可作为字段类型；map 保序/重复策略按
    `MessageConfig.duplicate`；字符串用 `abs_str::String<A>`）；
  - `DecodeAny` 标记 trait（`JsonFormatConfig` / `MpFormatConfig` 实现）；
  - `Extension` / `ExtensionValue<A>`（`Arc<dyn Any>` + `fallback()`；v0.3 无原生
    扩展 wire，上 wire 时降级 fallback）；
  - `Recording<A>`（中立树 + `SourceSpan`、保序/重复 key、Extension；可作为字段
    类型并捕获任意值）与重放驱动（完整 typed 协议：struct/map/enum(Array2/Map1)/
    Option/seq/leaf/SkipValue，失败保留记录节点原偏移）；
  - `Layer` / `LayerDecoder` / `LayerEncoder` / `Limits`（路径、限额；错误附
    `ErrorAttachment`）；
  - 回溯适配器：`PickFirst<(A, B, ...)>`（2..=4）、`OneOrMany<A, F = PreferOne>`、
    `DefaultOnError<A>`、`VecSkipError<A>`。缓冲上限由
    `TrDecodeCtx::dynamic_budget()` 控制（`DecodeCtx` 默认 1 MiB，可
    `with_dynamic_budget` 调整；超限 `LimitExceeded("buffer")`）。
- `cargo test --workspace` 默认不收集动态测试；用
  `cargo test -p abs_denco --features dynamic --offline`（及 json/mp 同名命令）运行。

## 7. 已验证的构建/运行矩阵

见 `scripts/verify-v0.3.sh`：默认 workspace 测试/clippy/doc、stable 构建、`no_std`
最小面、`dynamic` feature 测试、五种驱动测试、`type-id`、demo 构建。

## 8. 本轮已知边界

- 不支持 tuple struct；不支持非 `Same` 的 map key 适配器；
- 同一类型 ≥2 个 allocator 参数仍不生成 `TrDecode`；
- `#[denco(untagged)]` 的动态重试路径（非叶子 payload）本轮仍走编译期拒绝/静态
  wire 元数据路径，动态 untagged 变体尝试未启用；
- 字符串/数字的原始文本保真：`Value` 不保留原始数字文本；`Recording` 保留语义种类、
  顺序、重复 key、Extension 与源跨度，不承诺字节级 round-trip；
- `Extension` 在 JSON/MP wire 上没有原生表示：编码降级为 fallback；解码侧不会从
  wire 产生 Extension（可在动态值/Recording 中构造与保留）。
