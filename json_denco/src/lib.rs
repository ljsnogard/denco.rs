//! JSON 格式的 sans-io 编解码基础类型。
//!
//! 当前实现覆盖 `u64`、`str`、`[u8]`、`[u64]`，并分别提供 owned 与零拷贝
//! （借用输入缓存）两种字符串解码方式。实现处于阶段性阶段：编码器预生成字节，
//! 解码器按整条消息一次 `feed` 解析；trait 形状与错误偏移已经按正式契约设计。
//!
//! 具体类型：
//!
//! * [`en::JsonU64Encoder`]、[`en::JsonStrEncoder`]、[`en::JsonBytesEncoder`]、
//!   [`en::JsonVecU64Encoder`]；
//! * [`de::JsonU64Decoder`]、[`de::JsonStrDecoder`]、
//!   [`de::JsonBorrowingStrDecoder`]、[`de::JsonBytesDecoder`]、
//!   [`de::JsonVecU64Decoder`]。

#![no_std]

#[cfg(test)]
extern crate std;


mod error_;

pub mod de;
pub mod en;

pub use error_::{JsonDecodeError, JsonDecodeKind, JsonEncodeError, JsonEncodeErrKind};
