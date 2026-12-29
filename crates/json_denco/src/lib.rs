//! JSON 格式的 sans-io 编解码基础类型。
//!
//! 当前实现覆盖 `u64`、`str`、`[u8]`、`[u64]`，并分别提供 owned 与零拷贝
//! （借用输入缓存）两种字符串解码方式。实现处于阶段性阶段：编码器直接对着
//! 调用方的值切片写出，解码器按窗口增量解析；trait 形状与错误偏移已经按正式
//! 契约设计。
//!
//! 需要分配输出的解码器（`str` / `[u8]` / `[u64]`）把分配器作为类型参数，
//! 默认是 `Global`；可以传 `&'alloc Arena`（借用 arena）、`Arena`（持有分配器
//! 句柄）或默认的 `Global`。解码器只保存输出目标、分配器与状态；真正的
//! `feed` 推进在对应的 DecodeMachine 中，因此同一类型/算法的多个解码器可以
//! 共用同一个 DecodeMachine。
//!
//! 具体类型：
//!
//! * [`en::U64Encoder`]、[`en::StrEncoder`]、[`en::BytesEncoder`]、
//!   [`en::VecU64Encoder`]；
//! * [`de::U64Decoder`]、[`de::StrDecoder`]、[`de::BorrowingStrDecoder`]、
//!   [`de::BytesDecoder`]、[`de::VecU64Decoder`]；
//! * [`message`]：复合层（消息层）产品机，基于 `abs_denco::message` 的
//!   parser/generator trait 与事件/动作原语。动态动作（`NeedAny*`）与
//!   `SourceSpan` 无条件实现；`dynamic` feature 额外转发 `abs_denco/dynamic`
//!   并为 [`message::JsonFormatConfig`] 实现 `abs_denco::dynamic::DecodeAny`。

#![no_std]

extern crate alloc;

#[cfg(test)]
extern crate std;

mod error_;
pub(crate) mod format_;

pub mod de;
pub mod en;
pub mod message;

pub use error_::{JsonDecodeError, JsonDecodeKind, JsonEncodeError, JsonEncodeKind};
