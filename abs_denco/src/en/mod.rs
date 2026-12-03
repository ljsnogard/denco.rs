//! 编码侧（sans-io）的类型与状态机。
//!
//! 对外暴露两层：
//!
//! * 基础层：[`TrEncoder`]、[`TrEncodeMachine`]、[`EncodeMachineStatus`]、
//!   [`TrEncodeError`]，面向驱动与单个值；
//! * 用户类型层：[`TrEncodable`]、[`TrEncodeCtx`]、[`TrEncodeValue`]，面向
//!   derive 生成的用户类型状态机。
//!
//! 本模块只负责导出层级，具体实现分放在各子模块中。

mod ctx_;
mod encodable_;
mod encoder_;
mod error_;
mod machine_;
mod status_;
mod value_;

#[cfg(test)]
mod example_;

pub use ctx_::TrEncodeCtx;
pub use encodable_::TrEncodable;
pub use encoder_::TrEncoder;
pub use error_::TrEncodeError;
pub use machine_::TrEncodeMachine;
pub use status_::EncodeMachineStatus;
pub use value_::TrEncodeValue;
