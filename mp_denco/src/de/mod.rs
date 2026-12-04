//! MessagePack 基础类型解码器。
//!
//! 每个 Rust 基础类型一个文件；解码器拥有输出目标、分配器与解码状态，真正的
//! `feed` 推进由 DecodeMachine 完成。
//!
//! 这些叶子 codec 既可直接驱动，也被 [`crate::message`]（消息层）内部的
//! 标量/字符串/字节串 codec 复用。旧的单层格式上下文（`MpDecodeCtx` /
//! `StringDecoder` / `VecBytesDecoder` 等）已随旧用户类型层 API 一并删除。

mod borrowing_str_;
mod bytes_;
pub(crate) mod len_;
mod str_;
mod u64_;
mod vec_u64_;

pub use borrowing_str_::{BorrowingStrDecodeMachine, BorrowingStrDecoder};
pub use bytes_::{BytesDecodeMachine, BytesDecoder};
pub use str_::{StrDecodeMachine, StrDecoder};
pub use u64_::{U64DecodeMachine, U64Decoder};
pub use vec_u64_::{VecU64DecodeMachine, VecU64Decoder};
