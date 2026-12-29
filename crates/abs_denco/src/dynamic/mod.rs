//! v0.3 动态层：`Value<A>`、`Recording<A>`、`Extension`、`DecodeAny`、`Layer` /
//! `Limits` 与回溯适配器。
//!
//! 本模块由 `dynamic` feature 门控（默认关闭）。它建立在复合层动态协议之上：
//! 格式产品机在 [`crate::message::DecodeAction::NeedAny`] /
//! [`crate::message::DecodeAction::NeedAnyElemOrEnd`] /
//! [`crate::message::DecodeAction::NeedAnyEntryOrEnd`] 下读任意值并发出
//! [`crate::message::TokenEvent::SourceSpan`]；[`Value`] / [`Recording`] 是手写显式栈状态机，
//! 不递归调用栈。
//!
//! # 组成
//!
//! - [`Value<A>`](Value)：显式内存值树（标量保留具体 kind、字符串/容器 allocator
//!   泛型、map 保序，重复 key 策略由 `DuplicatePolicy` 配置）；
//! - [`Recording<A>`](Recording)：中立记录树（每节点带 [`SourceSpan`]、原样保留
//!   重复 key 与扩展值），可重放给任意 typed / 动态子机；
//! - [`Extension`] / [`ExtensionValue<A>`](ExtensionValue)：扩展原子，上 wire 时
//!   降级为 fallback；
//! - [`DecodeAny`]：格式配置的能力标记；
//! - [`replay_into`]：按子机动作把记录值合成为 `TokenEvent` 的重放驱动；
//! - [`Layer`] / [`LayerDecoder`] / [`LayerEncoder`] / [`Limits`]：事件中间件、
//!   路径与限额诊断；
//! - [`PickFirst`] / [`OneOrMany`] / [`DefaultOnError`] / [`VecSkipError`]：
//!   基于记录 + 重放的回溯/重试适配器。
//!
//! # 与 issue #29 的对应
//!
//! 动态协议、`Value`、`Extension`、`Recording`、`Layer`、回溯适配器、动态预算与
//! 错误附件的定稿见 issue #29；codec trait / `EncodeValue` / 错误附件见 issue #28；
//! 设计草稿见 `dev-notes/2026-12-30-v0.3-codec-adapters.md` §6/§7/§9/§12。

mod backtracking_;
mod decode_;
mod encode_;
mod extension_;
mod layer_;
mod recording_;
mod replay_;
mod tree_;
mod value_;

pub use backtracking_::{
    DefaultOnError, OneOrMany, PickFirst, PreferMany, PreferOne, VecSkipError,
};
pub use extension_::{Extension, ExtensionValue};
pub use layer_::{Layer, LayerDecoder, LayerEncoder, Limits};
pub use recording_::{Recording, RecordingNode, SourceSpan};
pub use replay_::replay_into;
pub use value_::{DecodeAny, Value, bytes_in, string_in};

// 常用配套类型从 `message` 转发导出，便于 `use abs_denco::dynamic::*` 后直接书写
// 配置与错误断言。
pub use crate::message::{DynamicBudget, ErrorAttachment, ErrorPath, PathSegment, TrMessageError};
