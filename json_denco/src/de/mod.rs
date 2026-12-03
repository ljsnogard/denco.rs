//! JSON 基础类型解码器。
//!
//! 每个 Rust 基础类型一个文件；解码器拥有输出目标、分配器与解码状态，真正的
//! `feed` 推进由 DecodeMachine 完成。

mod array_prefix_;
mod borrowing_str_;
mod bytes_;
mod ctx_;
mod str_;
mod u64_;
mod vec_u64_;

pub use borrowing_str_::{BorrowingStrDecodeMachine, BorrowingStrDecoder};
pub use bytes_::{BytesDecodeMachine, BytesDecoder};
pub use ctx_::{
    JsonDecodeCtx, JsonFieldHeadDecode, JsonLiteralDecode, StringDecoder, VecBytesDecoder,
};
pub use str_::{StrDecodeMachine, StrDecoder};
pub use u64_::{U64DecodeMachine, U64Decoder};
pub use vec_u64_::{VecU64DecodeMachine, VecU64Decoder};
