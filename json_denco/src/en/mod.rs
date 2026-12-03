//! JSON 基础类型编码器。
//!
//! 每个 Rust 基础类型一个文件；编码器只保存输入引用与编码状态，真正的
//! `feed` 推进由 EncodeMachine 完成。

mod array_prefix_;
mod bytes_;
mod ctx_;
mod str_;
mod u64_;
mod vec_u64_;

pub use bytes_::{BytesEncodeMachine, BytesEncoder};
pub use ctx_::{
    JsonEncodeCtx, JsonFieldHeadEncode, JsonLiteralEncode, StringEncoder, VecBytesEncoder,
};
pub use str_::{StrEncodeMachine, StrEncoder};
pub use u64_::{U64EncodeMachine, U64Encoder};
pub use vec_u64_::{VecU64EncodeMachine, VecU64Encoder};
