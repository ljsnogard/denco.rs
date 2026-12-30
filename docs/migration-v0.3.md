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
use abs_denco::adapters::{
    BTreeMap as AdaptBTreeMap, Check, DisplayFromStr, FromInto, Hex, Same, Validate,
    Vec as AdaptVec,
};
use abs_denco::message::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy};

#[derive(Encode, Decode)]
struct Config {
    #[denco(as = DisplayFromStr)]
    listen: std::net::IpAddr,
    #[denco(as = Option<DisplayFromStr>)]
    upstream: Option<std::net::IpAddr>,
    #[denco(as = AdaptVec<Hex>)] // 适配器 Vec 是 newtype，建议重命名导入（见下）
    blob: Vec<Vec<u8>>,
    #[denco(as = AdaptBTreeMap<_, AdaptVec<DisplayFromStr>>)]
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
  - `Vec<A>` 是与 `alloc::vec::Vec` **不同的 newtype**（避免与内置 `Vec<u8, A>` Bytes
    叶子 impl 的 coherence 冲突）。请用**重命名导入**或全路径，避免字段类型被遮蔽：
    `use abs_denco::adapters::Vec as AdaptVec;`，字段类型仍写标准 `Vec<u8>`、
    属性写 `#[denco(as = AdaptVec<Hex>)]`。
  - `BTreeMap`、`BTreeSet`、`Option` 是 core/alloc 类型的 re-export（同名同物）：
    既可以作字段类型，也可以作适配器（`BTreeMap<_, V>`、`BTreeSet<Same>`、
    `Option<A>`）；`BTreeMap`/`BTreeSet` 适配器仅支持默认 `Global` 容器（见 §8.7）。
- 缺省优先级：`#[denco(default)]` > codec `initial_value(&ctx)` > `MissingField`；
  显式 null 不触发 initial；固定顺序（MP Array）字段始终在场。
- 适配器作为 map key 本轮仅支持 `Same`（目标 key 类型实现 `TrMapKey`；内置整数族、
  `alloc::string::String` 与 `abs_str::String<Global>` 已实现）。示例见 §8.2。
- **手写 codec 类型作为字段**（示例见 §8.6）：普通字段位置仍沿用 derive 的嵌套用户类型入口
  （调用目标的 inherent `denco_encoder` / `denco_decoder` / `__denco_decoder_in_`）。
  手写 codec 类型（例如 `Value<A>` / `Recording<A>` 已内置这些入口）可以：
  1. 实现同名 inherent 入口；或
  2. 字段写 `#[denco(as = Same)]`（或 `encode_as`/`decode_as` 单侧——未指定方向对
     用户类型自动回退 `Same`），经 trait 工厂委托 `TrEncode`/`TrDecode`。
- **wire 元数据**（示例见 §8.4 / §8.5）：静态 untagged 叶子枚举与自定义 map key 仍依赖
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

## 8. 本轮已知边界（含最小示例）

> 示例约定：为了突出边界，部分片段省略了 JSON/MP 驱动循环与 `use`；
> `decode_json_dynamic` / `encode_json_dynamic` 表示用 `JsonDecoder` / `JsonEncoder`
> 包装 `Value::<Global>::decoder_with_ctx(ctx)` / `value.encoder_with_ctx(config.message)`
> 后以 1 字节窗口驱动；`decode_recording` 表示用 `Recording::<Global>` 做同样的动态捕获。
> 下列「编译失败」示例均已在 `dev/v0.3.0` 上实际编译核对报错文案。

### 8.1 不支持 tuple struct

```rust
use denco_derive::{Decode, Encode};

// 编译失败：
// error: denco derive 目前只支持具名字段 struct；tuple struct 暂不支持
#[derive(Encode, Decode)]
struct Wrapper(u32);

// 可行替代：具名字段，或手写 codec（`impl TrEncode`/`impl TrDecode`）
#[derive(Encode, Decode)]
struct GoodWrapper {
    value: u32,
}
```

### 8.2 map key 适配器仅支持 `Same`

`adapters::BTreeMap` 只实现了 `BTreeMap<Same, VA>`：key 位置只能用 `_` / `Same`
（使用目标 key 类型自身的 `TrMapKey`），不能把 leaf 适配器放在 key 上。

```rust
use std::collections::BTreeMap;
use abs_denco::adapters::{BTreeMap as AdaptBTreeMap, DisplayFromStr, Vec as AdaptVec};
use denco_derive::{Decode, Encode};

#[derive(Encode, Decode)]
struct Bad {
    // 编译失败（TrEncode/TrDecode 未满足：仅实现了 BTreeMap<Same, VA>）：
    // the trait bound `BTreeMap<DisplayFromStr, u32>: TrEncode<BTreeMap<String, u32>>`
    // is not satisfied
    #[denco(as = AdaptBTreeMap<DisplayFromStr, u32>)]
    bad: BTreeMap<String, u32>,
}

#[derive(Encode, Decode)]
struct Good {
    // 可行：key 用 `_`（= Same；String/整数/实现 TrMapKey 的无 tag enum），
    // value 用适配器。
    #[denco(as = AdaptBTreeMap<_, AdaptVec<DisplayFromStr>>)]
    good: BTreeMap<String, Vec<std::net::IpAddr>>,
    // key 的自定义叶子 union（如 `enum Key { Num(u16), Text(abs_str::String<Global>) }`）
    // 由 derive 自动实现 TrMapKey，可直接作为 `_`。
}
```

### 8.3 同一类型 ≥2 个 allocator 参数不生成 `TrDecode`

`TrEncode` 与 allocator 数量无关；`TrDecode` 只能从「一个 `Alloc` / 一个 provider」
构造输出，因此 ≥2 个 allocator 参数的类型不生成 `TrDecode`。

```rust
use core::{alloc::Allocator, marker::PhantomData};
use std::{alloc::Global, vec::Vec};
use abs_denco::message::{DecodeCtx, TrDecode};
use denco_derive::{Decode, Encode};

#[derive(Encode, Decode)] // Encode 生成；Decode 不生成 TrDecode impl
struct TwoAlloc<A: Allocator, B: Allocator> {
    nums: Vec<u64, A>,
    _second: PhantomData<B>,
}

// 编译失败：
// error[E0599]: no associated function or constant named `decoder_with_ctx`
//                found for struct `TwoAlloc<A, B>`
let _ = TwoAlloc::<Global, Global>::decoder_with_ctx(
    DecodeCtx::<Global, _>::default_alloc(config),
);

// 若字段是解码适配器或泛型委托，宏展开期直接报错：
// error: denco derive 的解码适配器字段 / 泛型委托字段要求类型有 0 或 1 个
//        allocator 类型参数；≥2 个 allocator 时无法确定子上下文 allocator 来源

// 可行替代：把两个 allocator 合并为一个（例如都用 `A`），或为类型手写 TrDecode
// （自行决定两个 allocator 的来源）。编码侧无需改动。
```

### 8.4 `#[denco(untagged)]` 的动态重试路径（非叶子 payload）未启用

静态 untagged 只做「叶子 kind 集合 + 单次宽解码」的零缓冲收敛（`TokenKindMask`），
不会记录整值并逐 variant 重试。因此：

```rust
use denco_derive::{Decode, Encode};

#[derive(Encode, Decode)]
struct Inner {
    id: u32,
}

// 编译失败：
// error: #[denco(untagged)] 不可用：variant `Inner` 的 payload 不是叶子值；
//        untagged 只支持标量 / String / Vec<u8> / Unit
#[derive(Encode, Decode)]
#[denco(untagged)]
enum Shape {
    Inner(Inner),
    Num(u32),
}

// auto 模式（不写 untagged）：上例会自动退回 tagged，可正常编解码
#[derive(Encode, Decode)]
enum AutoShape {
    Inner(Inner),
    Num(u32),
}
// AutoShape::Num(7) 编码为 ["Num", 7]（JSON）；
// 非叶子 payload 不会自动变成 untagged。

// 叶子 untagged 正例（零缓冲、可用作 map key）：
#[derive(Encode, Decode)]
#[denco(untagged)]
enum Key {
    Num(u16),
    Text(abs_str::String<std::alloc::Global>),
}
// Key::Num(300) 编码为 300，解码按值域收敛回 Num；文本 variant 走 String kind。
```

需要「多形状按尝试顺序解码」时，本轮用动态层替代：字段类型写 `Value<Global>`
后手动按形状分发，或使用 §6 的 `PickFirst` 等回溯适配器（记录值 + 重放）。

### 8.5 没有通用适配器 wire 元数据契约

静态多形状判断（untagged variant 选择、map key 联合）只认识两个 wire 元数据入口：
`TokenKindMask`（叶子 kind 集合）与 `TrMapKey::KINDS`。适配器没有通用的
「我仍是叶子 / 候选 kind / 是否转发内层」元数据 trait，因此适配器 payload **不能**
参与静态 untagged，适配器也不能作为 map key 适配器：

```rust
use abs_denco::adapters::DisplayFromStr;
use denco_derive::{Decode, Encode};

// 显式 untagged + 适配器 payload：编译失败
// error: #[denco(untagged)] 不可用：variant `Port` 的 payload 带适配器；
//        untagged 模式无法在编译期确定叶子 kind
#[derive(Encode, Decode)]
#[denco(untagged)]
enum Scalar {
    #[denco(as = DisplayFromStr)]
    Port(u16),
    Raw(u32),
}

// auto 模式下退回 tagged（不是报错）：
#[derive(Encode, Decode)]
enum AutoScalar {
    #[denco(as = DisplayFromStr)]
    Port(u16),
    Raw(u32),
}
// AutoScalar::Port(8080) 编码为 ["Port","8080"]（JSON，tagged）。

// 静态元数据的替代：叶子 kind 集合用 TokenKindMask；map key union 实现 TrMapKey；
// 其余多形状尝试请用 `PickFirst` / `Recording` 回溯（§6）。
```

### 8.6 手写 codec 类型作为普通字段：需 inherent 入口或 `as = Same`

普通字段位置的嵌套用户类型仍沿用 derive 的 inherent 入口约定
（`denco_encoder` / `denco_decoder` / `__denco_decoder_in_`）。只实现
`TrEncode` / `TrDecode` 的手写 codec 类型如果没有这些入口，直接当字段会报错：

```rust
use denco_derive::{Decode, Encode};
use my_codec::CustomU16; // 伪代码：只实现了 TrEncode/TrDecode（Alloc = Global）

// 编译失败：
// error[E0599]: no associated function or constant named `denco_decoder` found
//                for struct `CustomU16`
// error[E0599]: no method named `denco_encoder` found for struct `CustomU16`
#[derive(Encode, Decode)]
struct Bad {
    custom: CustomU16,
}

// 可行方案 1：`as = Same` 经 trait 工厂委托（0-alloc 父类型 / Alloc = Global）。
#[derive(Encode, Decode)]
struct Good {
    #[denco(as = Same)]
    custom: CustomU16,
}

// 可行方案 2：为 CustomU16 提供与 derive 生成物同名的 inherent 入口
// （`Value<A>` / `Recording<A>` 已内置这套入口，所以可以直接作字段，见 §6）。
// 单侧 `encode_as` / `decode_as` 对用户类型会自动回退到 `Same` 委托，无需 inherent
// 入口（要求父类型 0-alloc / `CustomU16::Alloc = Global`；自定义 allocator 目标需
// 显式适配器或 inherent 入口）。
use abs_denco::adapters::Same;
```

### 8.7 `BTreeMap` / `BTreeSet` 适配器仅支持默认 `Global` 容器

`BTreeMap`/`BTreeSet` 的自定义 allocator 容器仍依赖 nightly
`allocator_ext` + `btreemap_alloc`，而 `abs_denco` 为保持 `cargo +stable build`
门禁未启用这些 feature，因此适配器只实现默认 `Global` 容器：

```rust
#![feature(allocator_ext, btreemap_alloc)]

use core::alloc::Allocator;
use std::collections::BTreeSet;
use abs_denco::adapters::{BTreeSet as AdaptBTreeSet, Same};
use denco_derive::{Decode, Encode};

#[derive(Encode, Decode)]
struct Bad<A: Allocator> {
    // 编译失败：
    // the trait bound `BTreeSet<Same>: TrEncode<BTreeSet<u32, A>>` is not satisfied
    // （同理 TrDecode / AdapterDecode 也未满足）
    #[denco(as = AdaptBTreeSet<Same>)]
    bad: BTreeSet<u32, A>,
}

// 可行替代：不套适配器，让 derive 按 schema 展开 allocator-aware 容器；
// 需要 nightly `#![feature(allocator_ext, btreemap_alloc)]` 与 `AllocatorClone`。
use core::alloc::AllocatorClone;
#[derive(Encode, Decode)]
struct Native<A: AllocatorClone> {
    set: BTreeSet<u32, A>,
}
// 若只需要默认容器，则 `BTreeSet<Same>` / `BTreeMap<_, V>` 适配器可直接使用。
// 已完整验证见 `crates/denco-derive/tests/map_allocator_.rs`、
// `crates/denco-derive/tests/set_hash_allocator_.rs`。
```

### 8.8 `FromInto` / `TryFromInto` 的中间表示 `R` 必须 `Alloc = Global`

字段位置的 `FromInto<R>` / `TryFromInto<R>` 从父上下文投影 **Global** 子上下文，
因此要求 `R: TrDecode<R, Alloc = Global>`；`R` 不能用自定义 allocator 容器。

```rust
use std::alloc::Global;
use abs_denco::adapters::FromInto;
use abs_str::String as AbsString;
use denco_derive::{Decode, Encode};

#[derive(Encode, Decode)]
struct Bad {
    // 编译失败：
    // error[E0271]: type mismatch resolving
    //                `<String<&Global> as TrDecode>::Alloc == Global`
    #[denco(as = FromInto<AbsString<&'static Global>>)]
    bad: AbsString<&'static Global>,
}

// 可行：R 用 Global 容器（`String` / `Vec<u8>` / `u64` ...），目标类型做 From/Into：
#[derive(Clone)]
struct Name(String);
impl From<String> for Name { fn from(v: String) -> Self { Name(v) } }
impl From<Name> for String { fn from(v: Name) -> Self { v.0 } }

#[derive(Encode, Decode)]
struct Good {
    #[denco(as = FromInto<String>)]
    name: Name,
}
```

### 8.9 `PickFirst` 固定 `Alloc = Global`

`PickFirst` 用 `Global` 子上下文捕获/重放（候选需 `AdapterDecode<Global, T>`），
因此目标类型带自定义 allocator 时无法使用。

```rust
use core::alloc::Allocator;
use abs_denco::adapters::{DisplayFromStr, PickFirst};
use abs_str::String as AbsString;
use denco_derive::{Decode, Encode};

#[derive(Encode, Decode)]
struct Bad<A: Allocator + Clone> {
    // 编译失败：
    // error[E0271]: type mismatch resolving
    //                `<String<A> as TrDecode>::Alloc == Global`
    #[denco(as = PickFirst<(_, DisplayFromStr)>)]
    bad: AbsString<A>,
}

// 可行：目标选无 allocator / Global 类型（u64、String、Vec<u8>…）。
#[derive(Encode, Decode)]
struct Good {
    #[denco(as = PickFirst<(_, DisplayFromStr)>)]
    id: u64, // JSON 写 42 或 "42" 都能解
}
// `OneOrMany` / `VecSkipError` 目标为 `Vec<T, AOuter>`（同 allocator 策略），
// `DefaultOnError<A>` 转发内层适配器的 allocator 策略。
```

### 8.10 字符串/数字的原始文本与格式元数据保真

`Value` 只保存语义值与 canonical 种类，不保存原始数字文本/空白/转义；
`Recording` 保存语义树、源跨度、顺序、重复 key 与 Extension，但同样不承诺字节级
round-trip。

```rust
use std::alloc::Global;
use abs_denco::dynamic::{Recording, Value, string_in};

// 数字文本：`1.00` 捕获为 `Value::F64(1.0)`，再编码是 `1`（不保留 "1.00"）。
let value: Value<Global> = decode_json_dynamic(b"1.00"); // F64(1.0)
assert_eq!(value, Value::F64(1.0));
assert_eq!(encode_json_dynamic(&value), b"1");

// 非 canonical 变体：JSON 动态整数一律收敛为 U64/I64/U128/I128；
// Char 收敛为 String；Bytes 在 JSON 上表现为整数序列（解码为 Seq<U64>）。
let u8_value = Value::<Global>::U8(7);
assert_eq!(decode_json_dynamic(&encode_json_dynamic(&u8_value)), Value::U64(7));
let ch = Value::<Global>::Char('中');
assert_eq!(
    decode_json_dynamic(&encode_json_dynamic(&ch)),
    Value::String(string_in("中", Global)),
);

// Recording：`{ "x" : 1.00 }`（14 字节）记录为
// Map[(String("x"), F64(1.0))]，根 span 为 [0, 14)；重编码得到 `{"x":1}`。
let recording: Recording<Global> = decode_recording(b"{ \"x\" : 1.00 }");
assert_eq!(recording.root().span().map(|s| (s.start, s.end)), Some((0, 14)));
assert_eq!(encode_recording(&recording), b"{\"x\":1}");
// 保留：语义种类、key 顺序、重复 key、Extension、span；
// 不保留：空白、转义原文、数字字面量文本、注释等格式细节。
// 需要字节级保真时请在格式层保存原始输入（Recording 的 raw 扩展未在本轮启用）。
```

### 8.11 `Extension` 在 JSON/MP wire 上没有原生表示

`Extension` 只存在于动态内存值/`Recording` 中；上 wire 时由动态编码器写出
`fallback()`，解码侧得到的也是 fallback 的普通 `Value`，不会重新变成 Extension。

```rust
use std::alloc::Global;
use abs_denco::dynamic::{Extension, ExtensionValue, Value};

#[derive(Debug, PartialEq)]
struct Port(u16);
impl Extension for Port {
    const NAME: &'static str = "port";
    fn fallback<A: std::alloc::Allocator + Clone>(&self, _alloc: A) -> Value<A> {
        Value::U16(self.0) // 降级为核心值
    }
}

// 内存中保留扩展身份与精确语义：
let ext = ExtensionValue::new(Port(8080), Value::<Global>::U16(8080));
assert_eq!(ext.downcast_ref::<Port>().map(|p| p.0), Some(8080));
let on_wire = Value::<Global>::Extension(ext);

// 上 wire 只写 fallback `8080`：
// JSON: b"8080"；MP: [0xcd, 0x1f, 0x90]（uint16）
// 解码回来是普通 Value（JSON 收敛为 U64(8080)，MP 为 U16(8080)），
// 不再是 Extension（`decode_json_dynamic` / `decode_mp_dynamic` 为示例约定 helper）：
let decoded_json: Value<Global> = decode_json_dynamic(&encode_json_dynamic(&on_wire));
assert_eq!(decoded_json, Value::U64(8080));
let decoded_mp: Value<Global> = decode_mp_dynamic(&encode_mp_dynamic(&on_wire));
assert_eq!(decoded_mp, Value::U16(8080));
```

需要原生扩展 wire 时须由格式层扩展（例如 MP ext 类型），本轮未启用；未知扩展无法
降级时才应显式报错，而不是静默改写语义。

### 8.12 `Recording` 重放不支持 `Bare` enum

`Recording` 是**没有 schema 的中立树**。JSON/MP 的 `Array2`（`[variant, payload]`）
与 `Map1`（`{variant: payload}`）可以从树形唯一识别；`Bare`（裸标识 + 后续 payload）
在 wire 上不是单个自定界值，记录树无法判断它属于同一个 enum，因此重放给
`NeedEnumHead` 时返回 `Unsupported("recording enum bare")`：

```rust
use std::alloc::Global;
use abs_denco::dynamic::{Recording, replay_into};
use abs_denco::message::{DecodeCtx, TrMessageError};
use denco_derive::Decode;
use json_denco::message::JsonFormatConfig;

// 非叶子 enum（确保走 tagged / NeedEnumHead，而非叶子 untagged）。
#[derive(Decode)]
enum Shape {
    Unit,
    Num(u32),
    List(Vec<u32>),
}

// MP `wrap = Bare` 的 wire 是「标识值 + payload 值」两个 MP 值；动态捕获只能
// 记下第一个标识值（标量节点）：例如 `MpEnumRepr { wrap: MpEnumWrap::Bare,
// ..MpEnumRepr::tagged() }` 编码 `Shape::Num(1)` 得到 `u16标识 + 整数1`。
// 这里用 JSON 标量 `"Unit"` 模拟同样的「记录节点是标量、typed enum 期待 enum 头」：
let recording: Recording<Global> = decode_recording(b"\"Unit\"");
let config = JsonFormatConfig::compact_default();
let parser = Shape::decoder_with_ctx(
    DecodeCtx::<Global, _>::default_alloc(config.message),
);
let error = replay_into::<Shape, _, _>(parser, &recording).unwrap_err();
assert_eq!(error, TrMessageError::unsupported("recording enum bare"));
// 附件保留记录节点原偏移（此例根节点 offset = 0）。
```

若需要 `Recording` 回溯 enum，请使用 `Array2` / `Map1` 的 enum 配置（默认 tagged
即 `Array2`）；`Bare` 配置请避免走 Recording 回溯路径，或改用手写 parser。
