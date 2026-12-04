//! MessagePack 格式的 sans-io 编解码基础类型。
//!
//! 当前覆盖 `u64`、`str`、`[u8]`（`bin`）、`[u64]`（`array`），并分别提供
//! owned 与零拷贝字符串解码。需要分配输出的解码器把分配器作为类型参数，默认
//! 是 `Global`；可以借用 arena（`&'alloc Arena`）、持有分配器句柄或回退到
//! `Global`。解码器只保存输出目标、分配器与状态；真正的 `feed` 推进在对应的
//! DecodeMachine 中，因此同一类型/算法的多个解码器可以共用同一个 DecodeMachine。
//!
//! 具体类型：
//!
//! * [`en::U64Encoder`]、[`en::StrEncoder`]、[`en::BytesEncoder`]、
//!   [`en::VecU64Encoder`]；
//! * [`de::U64Decoder`]、[`de::StrDecoder`]、[`de::BorrowingStrDecoder`]、
//!   [`de::BytesDecoder`]、[`de::VecU64Decoder`]；
//! * [`message`]：复合层（消息层）产品机，基于 `abs_denco::message` 的
//!   parser/generator trait 与事件/动作原语。

#![no_std]

extern crate alloc;

#[cfg(test)]
extern crate std;

mod error_;
pub(crate) mod format_;
mod tag_;

pub mod de;
pub mod en;
pub mod message;

pub use error_::{MpDecodeError, MpDecodeKind, MpEncodeError, MpEncodeKind};
