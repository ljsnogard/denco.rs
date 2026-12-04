//! 复合层（消息层）公共 API：跨格式共享的语义原语、parser/generator trait、
//! 语义错误与消息配置。
//!
//! 本模块是 **additive** 提升：既有 `de` / `en` 基础层 API 不受影响。格式差异
//! 只允许出现在 token 层与 format 产品机；复合层只处理语义 token 与动作。
//!
//! # 生命周期契约
//!
//! [`TokenEvent`] / [`FieldKey`] / [`ValueRef`] 里的借用只在本次
//! [`TrMessageDecoder::on_event`] 调用内有效；parser 生成物不得把它们保存进
//! 状态或槽。需要保留时必须在 `on_event` 内拷贝到自有槽（v0.2 采用
//! span + scratch 路径，见 `dev-notes/2026-12-05-message-layer-public-api.md`）。
//!
//! # 封闭枚举
//!
//! 本模块的公共枚举都不加 `#[non_exhaustive]`：新增变体视为 breaking（0.x
//! 接受）。derive 生成物可以穷尽 `match`。
//!
//! # no_std
//!
//! 本模块只依赖 `core`，不依赖 `alloc`：事件只借出 [`ValueRef`]，消息层负责
//! 分配输出。

mod config_;
mod decoder_;
mod encoder_;
mod error_;
mod primitives_;

pub use config_::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy};
pub use decoder_::TrMessageDecoder;
pub use encoder_::TrMessageEncoder;
pub use error_::TrMessageError;
pub use primitives_::{
    DecodeAction, EncodeAck, EncodeAction, FieldKey, FieldRef, TagWidth, TokenEvent, TokenKind,
    ValueRef,
};
