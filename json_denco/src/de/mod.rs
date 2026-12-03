//! JSON 基础类型解码器。
//!
//! 每个 Rust 基础类型一个文件；解码器拥有输出暂存位置与分配器，状态机只持有
//! 解码器引用并推进解码阶段。

mod array_prefix_;
mod borrowing_str_;
mod bytes_;
mod str_;
mod u64_;
mod vec_u64_;

pub use borrowing_str_::{BorrowingStrDecodeMachine, BorrowingStrDecoder};
pub use bytes_::{BytesDecodeMachine, BytesDecoder};
pub use str_::{StrDecodeMachine, StrDecoder};
pub use u64_::{U64DecodeMachine, U64Decoder};
pub use vec_u64_::{VecU64DecodeMachine, VecU64Decoder};
