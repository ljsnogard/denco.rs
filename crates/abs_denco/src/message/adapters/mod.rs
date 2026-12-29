//! v0.3 静态适配器：`as` / `encode_as` / `decode_as` 属性与 trait 工厂使用。
//!
//! 适配器是零尺寸（或仅携带策略标记）的类型，实现 `TrEncode<Target>` /
//! `TrDecode<Target>`，并可实现 [`AdapterDecode`](crate::message::AdapterDecode)
//! 声明从父上下文投影子上下文的方式（Global 子上下文或同 allocator 子上下文）。
//! derive 生成物把适配器当作不透明子机：decode 用
//! `<Adapter as TrDecode<T>>::decoder_with_ctx(<Adapter as AdapterDecode<父 Alloc, T>>::decode_ctx(&parent))`，
//! encode 用 `<Adapter as TrEncode<T>>::encoder_with_ctx(value, config)`。
//!
//! 本模块同时是 `abs_denco::adapters` 的 re-export 源（crate 根 `pub use
//! message::adapters`），因此 [`Same`] 既可从 `abs_denco::message::adapters::Same`
//! 访问，也可从 `abs_denco::adapters::Same` 访问；derive 把属性里的 `_` 固定解析为
//! `::abs_denco::message::adapters::Same`。
//!
//! # 提供的适配器
//!
//! - 叶子 / 转换：
//!   - [`Same`]：使用目标类型自身的 codec（属性里写 `_`）；
//!   - [`DisplayFromStr`]：`Display` / `FromStr` 字符串适配（`Alloc = Global`）；
//!   - [`FromInto`] / [`TryFromInto`]：经中间表示 `R` 转换（编码经 owned 动作
//!     缓冲重放；字段位置的 `R::Alloc = Global`）；
//!   - [`Hex`] / [`Base64`] / [`Base64Url`]：字节串文本编码；目标
//!     `Vec<u8, A>`（同 allocator 投影）、`[u8; N]`（Global 投影）、编码另支持
//!     `&'a [u8]`；
//!   - [`Check`] 与 [`Validate`]：解码完成后校验（失败
//!     `TrMessageError::validation_failed(msg)`），并过滤非法 `initial_value`。
//! - 容器 / 组合器：
//!   - [`Option`]：`Option<A>` 适配 `Option<T>`；`None` 写显式 null，起始阶段
//!     收到 null 事件产出 `Some(None)`，`initial_value = Some(None)`。字段在
//!     `OptionRepr::Absent` 下的省略由父机（derive）负责，适配器只处理值本身；
//!   - [`Vec`]：newtype `adapters::Vec<A>` 适配 `Vec<T, AOuter>`（同 allocator
//!     策略；newtype 用于避开与内置 `Vec<u8, A>` Bytes 叶子 impl 的 coherence）；
//!   - [`BTreeMap`]：newtype `adapters::BTreeMap<Same, VA>` 适配
//!     `BTreeMap<K, V>`（key 仅 `Same`，`K: TrMapKey<Alloc = Global>`；value 用
//!     `VA`）；只支持默认 Global 容器；
//!   - [`BTreeSet`]：直接为 core `BTreeSet<A>` 实现，适配 `BTreeSet<T>`（只支持
//!     默认 Global 容器，元素 `A: AdapterDecode<Global, T>`）；
//!   - 数组 `[A; N]` 适配 `[T; N]`；元组 `(A, B)` / `(A, B, C)` /
//!     `(A, B, C, D)` 适配同元数目标元组。
//! - `dynamic` feature 下的回溯适配器：`PickFirst`、`OneOrMany`、`DefaultOnError`、
//!   `VecSkipError`（由 `dynamic` 模块实现，lead 在本模块下 re-export）。
//!
//! # allocator 与子上下文策略
//!
//! - **Global 子上下文**：叶子适配器（`DisplayFromStr`）、`FromInto`/`TryFromInto`
//!   的中间表示、`[u8; N]` 字节解码、`BTreeMap`/`BTreeSet` 的 Global 容器：从父
//!   `MessageConfig` 构造 `DecodeCtx<Global, DefaultProvider>`，并继承父
//!   `dynamic_budget()`（`DecodeCtx::default_alloc(parent.message_config())
//!   .with_dynamic_budget(parent.dynamic_budget())`），保证字段内嵌套的回溯适配器/
//!   Recording 仍看到父预算。
//! - **同 allocator 子上下文**：`Vec<A>`、`Option<A>` 的内层容器、`Hex` 等对
//!   `Vec<u8, A>` 的目标、数组/元组（委托首元素适配器）：克隆父上下文或委托内层
//!   `AdapterDecode` 的 `Ctx`。
//! - **限制**：`BTreeMap<K, V, A>` / `BTreeSet<T, A>` 的 allocator 参数依赖 nightly
//!   的 `allocator_ext` + `btreemap_alloc`（当前 crate 未启用；`cargo +stable
//!   build` 门禁要求保持关闭），因此 `BTreeMap`/`BTreeSet` 适配器只支持默认
//!   Global 容器；`FromInto`/`TryFromInto` 的 `R::Alloc` 必须为 Global；元组各位置
//!   必须能在首位置适配器的 `Alloc` 下解码（全叶子或全同 allocator 容器）。
//!
//! # 缺省值（`initial_value`）
//!
//! `Option<A>` 返回 `Some(None)`；`Check<V, A>` 转发 `A` 并过滤非法初值；
//! `FromInto`/`TryFromInto` 转发 `R` 并转换（`TryFromInto` 只保留转换成功的值）；
//! 其余叶子与容器适配器返回 `None`（缺少字段不会自动补空容器或零值）。
//! `#[denco(default)]` 与 `initial_value` 的优先级由 derive/父机实现；显式 null 由
//! codec 处理，不触发 `initial_value`。
//!
//! # 错误映射
//!
//! - 值的 wire 形状不符（非 String 给文本适配器、非预期事件等）→
//!   `TrMessageError::WrongType`；
//! - 值级语义失败（`FromStr`/转换/编码校验/number 解析、`Check`）与非法文本 →
//!   `TrMessageError::validation_failed(...)`，载荷为静态消息（`"DisplayFromStr"`、
//!   `"TryFromInto"`、`"Hex"`、`"Base64"`、`"Base64Url"` 或 `Validate` 返回的消息）。
//!   编码侧的 `TryFromInto` 转换失败经 `EncodeAction::Fail` 上报；
//! - 容器计数不符 → `TrMessageError::CountMismatch`。
//!
//! 批量实现由各子模块提供，本文件只做导出层级、不放实际逻辑。

mod array_;
mod bytes_;
mod check_;
mod convert_;
mod map_;
mod option_;
mod owned_actions_;
mod same_;
mod seq_;
mod set_;
mod text_;
mod tuple_;
mod vec_;
mod wire_;

// core 类型的适配器直接复用：`BTreeSet<A>` 与 `Option<A>`。
pub use alloc::collections::BTreeSet;
pub use core::option::Option;

pub use bytes_::{Base64, Base64Url, Hex};
pub use check_::{Check, Validate};
pub use convert_::{FromInto, TryFromInto};
pub use map_::BTreeMap;
pub use same_::Same;
pub use text_::DisplayFromStr;
pub use vec_::Vec;

// 回溯/重试适配器同时从 `abs_denco::adapters` 暴露（`dynamic` feature）。
#[cfg(feature = "dynamic")]
pub use crate::dynamic::{
    DefaultOnError, OneOrMany, PickFirst, PreferMany, PreferOne, VecSkipError,
};
