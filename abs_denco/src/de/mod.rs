//! 解码侧（sans-io）的类型与状态机。
//!
//! 对外暴露两套解码入口：
//!
//! * [`TrDecoder`] / [`TrDecodeMachine`]：流式输入（ring buffer、socket），
//!   状态机不保存输入切片，输出走 owned 值或外部 arena；
//! * [`TrBorrowingDecoder`] / [`TrBorrowingDecodeMachine`]：稳定输入缓存
//!   （mmap、驱动方缓冲、整条消息），输出可以零拷贝借用输入。
//!
//! 两套入口的错误类型都受 [`TrDecodeError`] 约束，必须携带失败偏移。
//! 本模块只负责导出层级，具体实现分放在各子模块中。

mod decoder_;
mod error_;
mod machine_;
mod status_;

#[cfg(test)]
mod example_;

pub use decoder_::{TrBorrowingDecoder, TrDecoder};
pub use error_::TrDecodeError;
pub use machine_::{TrBorrowingDecodeMachine, TrDecodeMachine};
pub use status_::DecodeMachineStatus;
