//! 编码侧（sans-io）的类型与状态机。
//!
//! 对外暴露基础层：[`TrEncoder`]、[`TrEncodeMachine`]、[`EncodeMachineStatus`]、
//! [`TrEncodeError`]，面向驱动与单个值。
//!
//! 用户类型层已迁移到 [`crate::message`]（复合层 parser/generator 机器 trait +
//! 事件/动作原语）；旧的单层 ctx 投影（`TrEncodable` / `TrEncodeCtx` /
//! `TrEncodeValue`）已删除。
//!
//! 本模块只负责导出层级，具体实现分放在各子模块中。

mod encoder_;
mod error_;
mod machine_;
mod status_;

pub use encoder_::TrEncoder;
pub use error_::TrEncodeError;
pub use machine_::TrEncodeMachine;
pub use status_::EncodeMachineStatus;
