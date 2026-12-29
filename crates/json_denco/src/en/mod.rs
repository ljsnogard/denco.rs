//! JSON 基础类型编码器。
//!
//! 每个 Rust 基础类型一个文件；编码器只保存输入引用与编码状态，真正的
//! `feed` 推进由 EncodeMachine 完成。
//!
//! 这些叶子 codec 既可直接驱动，也被 [`crate::message`]（消息层）内部的
//! 标量/字符串/字节串 codec 复用。旧的单层格式上下文（`JsonEncodeCtx` /
//! `StringEncoder` / `VecBytesEncoder` 等）已随旧用户类型层 API 一并删除。

mod array_prefix_;
mod bytes_;
mod str_;
mod u64_;
mod vec_u64_;

pub use bytes_::{BytesEncodeMachine, BytesEncoder};
pub use str_::{StrEncodeMachine, StrEncoder};
pub use u64_::{U64EncodeMachine, U64Encoder};
pub use vec_u64_::{VecU64EncodeMachine, VecU64Encoder};
