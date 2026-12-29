//! 复合层（消息层）公共 API：跨格式共享的语义原语、parser/generator trait、
//! 语义错误与消息配置。
//!
//! 本模块是 **additive** 提升：既有 `de` / `en` 基础层 API 不受影响。格式差异
//! 只允许出现在 token 层与 format 产品机；复合层只处理语义 token 与动作。
//!
//! # 用户类型与内置叶子入口
//!
//! [`TrMessageDecoder`] / [`TrMessageEncoder`] 是机器 trait；类型上的
//! “T 可编码 / 可解码”约束由 [`TrEncode`] / [`TrDecode`] 表达。二者只统一
//! 构造入口：`encoder_with_ctx` / `decoder_with_ctx`，不进入生成的状态机。
//! 两者都带目标类型参数（`TrEncode<T = Self>` / `TrDecode<T = Self>`），适配器
//! 写作 `impl TrEncode<Target> for Adapter`；上下文由 [`TrEncodeCtx`] /
//! [`TrDecodeCtx`] 描述，[`DecodeCtx`] 是同时覆盖 `Default` / `Clone` allocator
//! 的标准实现。`value.encoder_with_ctx(config)` 的便捷方法调用由 [`TrEncodeExt`]
//! 提供。
//!
//! # 适配器与 owned 编码值
//!
//! 字段/payload 的适配器（`#[denco(as/encode_as/decode_as = ...)]`）统一走
//! trait 工厂；[`AdapterDecode`] 描述适配器如何从父上下文投影子上下文（Global
//! 或同 allocator）。`abs_denco::adapters` 提供 `Same`、叶子适配器、容器组合器
//! 与 `dynamic` feature 下的回溯适配器。
//!
//! 编码动作里的叶子值用 [`EncodeValue`]：借用标量/`&str`/`&[u8]`/`Null` 之外
//! 还有 `OwnedString` / `OwnedBytes`，使适配器可以把临时合成数据交给 format
//! 产品机跨 `feed` 持有。generator 侧错误经 [`EncodeAction::Fail`] 上报。
//!
//! # 错误附件
//!
//! [`TrMessageError`] 是 `Copy` 的轻量错误载体（语义种类 + 可选
//! [`ErrorAttachment`]）。附件承载 [`ErrorPath`]（字段/下标/map key 路径）、源
//! 位置、校验消息与回溯候选错误，由 `Layer`、`Check` 与记录值重放驱动填充；
//! 格式错误类型通过 `attachment()` 透传。
//!
//! # 动态协议
//!
//! `DecodeAction::{NeedAny, NeedAnyElemOrEnd, NeedAnyEntryOrEnd}` 与
//! [`TokenEvent::SourceSpan`] 供手写动态状态机（`Value` / `Recording` / 回溯
//! 适配器）使用；typed parser 不构造这些动作，只在子机转发路径机械转发。
//! 用户可见动态 API 位于 `abs_denco::dynamic`（`dynamic` feature，默认关闭）。
//!
//! 除 `#[derive(Encode/Decode)]` 生成的用户类型外，本模块也为内置叶子类型
//! （`u8..=u128`、`i8..=i128`、`f32`/`f64`、`bool`、`char`、`()`、`&str`、
//! `&[u8]`、`alloc::string::String`、`Vec<u8, A>` 以及 `str_alloc` feature 下的
//! `abs_str::String<A>`）直接实现 [`TrEncode`] / [`TrDecode`]（借用切片仅实现
//! 编码），映射规则与规范 [`TokenKind`] 一致。手写自定义 wire 时可直接复用，
//! 无需自行定义标量 generator / parser。
//!
//! # 生命周期契约
//!
//! [`TokenEvent`] / [`FieldKey`] / [`ValueRef`] 里的借用只在本次
//! [`TrMessageDecoder::on_event`] 调用内有效；parser 生成物不得把它们保存进
//! 状态或槽。需要保留时必须在 `on_event` 内拷贝到自有槽（v0.2 采用
//! span + scratch 路径，见 `dev-notes/2026-12-05-message-layer-public-api.md`）。
//!
//! # 显式 null 的两种表示
//!
//! - leaf `Option<T>`：发 [`TokenEvent::Value`] 且 `value = ValueRef::Null`，
//!   `kind` 仍携带 `T` 的类型信息；
//! - 容器型 `Option<struct>` / `Option<seq>` / `Option<map>`：发
//!   [`TokenEvent::Null`]（无 kind）。token 层在
//!   [`DecodeAction::NeedStructBeginOrNull`] /
//!   [`DecodeAction::NeedSeqBeginOrNull`] /
//!   [`DecodeAction::NeedMapBeginOrNull`] 下探测到格式显式 null 时发出，否则按
//!   普通 begin 动作继续；
//! - 序列元素位置的容器 null（`Vec<Option<Inner>>`）：由
//!   [`DecodeAction::NeedElemOrEnd`] 的 `allow_null` + [`ElemKind`] 决定，也发
//!   [`TokenEvent::Null`]（与字段位置容器 Option 一致）。
//!
//! # 叶子级无 tag 联合
//!
//! [`TrMapKey`] 约束自由 map 的 key 位置：它声明 key 的候选 kind 集合与编码
//! 投影，解码仍用 [`TrDecode`] 构造 key 子机；动作侧对应
//! [`DecodeAction::NeedEntryOrEnd`] 的 [`ElemKind`] 与
//! [`EncodeAction::WriteEntryBeginOneOf`]。
//!
//! [`DecodeAction::NeedValueOneOf`] 用 [`TokenKindMask`] 显式声明「这些叶子 kind
//! 都接受」，token 层按格式首字节 / 首字符把候选收敛到唯一 concrete kind 后走既有
//! leaf codec；它不引入 `DecodeAny`、不回溯、不缓冲整值，也不支持 struct/vec/map
//! 的无 tag enum。整数族的重叠候选（`U16 | U32`）由「一次宽解码 + 按
//! [`TokenKind`] 声明顺序的值域 first-fit」收敛，等价于 serde untagged 的
//! 逐 variant 重试，但不需要整值缓冲或回溯；非整数族（`String | Char`、bin 与
//! `U128`/`I128`、多个浮点 kind）仍要求 wire-disjoint，wire 歧义时不做隐式
//! canonical 选择。序列元素位置用 [`ElemKind::ValueOneOf`] 表达同一语义。
//!
//! 显式 null：`NeedValueOneOf` 的 [`TokenKindMask::UNIT`] 位表示接受
//! `Value { kind: Unit, value: Null }`；元素位置的 `allow_null` 也发
//! `Value { kind: Unit, value: Null }`。`OptionRepr` 的字段级 nil 析取不适用于
//! OneOf 动作。
//!
//! # 封闭枚举
//!
//! 本模块的公共枚举都不加 `#[non_exhaustive]`：新增变体视为 breaking（0.x
//! 接受）。derive 生成物可以穷尽 `match`。
//!
//! # no_std
//!
//! `abs_denco` 本身是 `no_std` + `alloc`（`extern crate alloc`）；本模块不解码
//! 输出容器，只在错误附件（仅错误路径）、`EncodeValue` owned 变体与
//! `ErrorPath` 上使用分配。事件只借出 [`ValueRef`]，消息层负责分配输出。

pub mod adapters;

mod arena_;
mod codec_;
mod config_;
mod decoder_;
mod encoder_;
mod error_;
mod leaf_;
mod map_key_;
mod primitives_;

#[doc(hidden)]
pub mod __alloc;

// allocator provider 的稳定公开路径：`abs_denco::message::AllocProvider` 等。
// `__alloc` 继续保留给 derive 生成物兼容；两者指向同一组类型。
pub use __alloc::{AllocProvider, DefaultProvider, ValueProvider};

pub use codec_::{
    AdapterDecode, DecodeCtx, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx, TrEncodeExt, TrMapKey,
};
pub use config_::{
    DuplicatePolicy, DynamicBudget, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy,
};
pub use decoder_::TrMessageDecoder;
pub use encoder_::TrMessageEncoder;
pub use error_::{ErrorAttachment, ErrorPath, PathSegment, TrMessageError, TrMessageErrorKind};
pub use primitives_::{
    DecodeAction, ElemKind, EncodeAck, EncodeAction, EncodeValue, EnumWrap, FieldKey, FieldRef,
    TagWidth, TokenEvent, TokenKind, TokenKindMask, ValueRef,
};

#[doc(hidden)]
pub use arena_::{copy_bytes_in, copy_slice_in, copy_slice_mut_in, copy_str_in};
