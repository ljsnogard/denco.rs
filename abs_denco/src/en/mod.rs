//! 编码侧（sans-io）的类型与状态机。
//!
//! 对外暴露 [`TrEncoder`]、[`TrEncodeMachine`]、[`EncodeMachineStatus`] 和
//! [`TrEncodeError`]。本模块只负责导出层级，具体实现分放在各子模块中。

mod encoder_;
mod error_;
mod machine_;
mod status_;

#[cfg(test)]
mod example_;

pub use encoder_::TrEncoder;
pub use error_::TrEncodeError;
pub use machine_::TrEncodeMachine;
pub use status_::EncodeMachineStatus;
