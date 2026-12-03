//! MessagePack 格式的 sans-io 编解码基础类型。
//!
//! 当前覆盖 `u64`、`str`、`[u8]`（`bin`）、`[u64]`（`array`），并分别提供
//! owned 与零拷贝字符串解码。实现处于阶段性阶段：编码器预生成字节，解码器按
//! 整条消息一次 `feed` 解析；trait 形状与错误偏移已经按正式契约设计。
//!
//! 具体类型：
//!
//! * [`en::MpU64Encoder`]、[`en::MpStrEncoder`]、[`en::MpBytesEncoder`]、
//!   [`en::MpVecU64Encoder`]；
//! * [`de::MpU64Decoder`]、[`de::MpStrDecoder`]、[`de::MpBorrowingStrDecoder`]、
//!   [`de::MpBytesDecoder`]、[`de::MpVecU64Decoder`]。

#![no_std]

#[cfg(test)]
extern crate std;

mod error_;
mod tag_;

pub mod de;
pub mod en;

pub use error_::{MpDecodeError, MpDecodeKind, MpEncodeError, MpEncodeKind};
