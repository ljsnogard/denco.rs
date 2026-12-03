//! MessagePack 格式的 sans-io 编解码基础类型。
//!
//! 当前覆盖 `u64`、`str`、`[u8]`（`bin`）、`[u64]`（`array`），并分别提供
//! owned 与零拷贝字符串解码。需要分配输出的解码器把分配器作为类型参数，默认
//! 是 `Global`；可以借用 arena（`&'alloc Arena`）、持有分配器句柄或回退到
//! `Global`。状态机是解码器的薄视图，只推进阶段与进度。
//!
//! 具体类型：
//!
//! * [`en::U64Encoder`]、[`en::StrEncoder`]、[`en::BytesEncoder`]、
//!   [`en::VecU64Encoder`]；
//! * [`de::U64Decoder`]、[`de::StrDecoder`]、[`de::BorrowingStrDecoder`]、
//!   [`de::BytesDecoder`]、[`de::VecU64Decoder`]。

#![no_std]

extern crate alloc;

#[cfg(test)]
extern crate std;

mod error_;
mod tag_;

pub mod de;
pub mod en;

pub use error_::{MpDecodeError, MpDecodeKind, MpEncodeError, MpEncodeKind};
