//! JSON 基础类型编码器。
//!
//! 每个 Rust 基础类型一个文件；编码器拥有值引用与游标，状态机只持有编码器引用
//! 并推进编码阶段。

mod array_prefix_;
mod bytes_;
mod str_;
mod u64_;
mod vec_u64_;

pub use bytes_::{BytesEncodeMachine, BytesEncoder};
pub use str_::{StrEncodeMachine, StrEncoder};
pub use u64_::{U64EncodeMachine, U64Encoder};
pub use vec_u64_::{VecU64EncodeMachine, VecU64Encoder};
