//! JSON 复合层（消息层）产品机：把 JSON token 层与 `abs_denco::message` 的
//! parser/generator trait 组装起来。
//!
//! 本模块是 **additive**：不改旧 `de` / `en` / `ctx` 用户类型层 API。产品机是
//! 唯一知道窗口与累计偏移/写出量的层：
//!
//! * 解码：把 JSON 字节（对象/数组/字符串/数字/`null`）解析成语义
//!   [`abs_denco::message::TokenEvent`] 喂给
//!   [`abs_denco::message::TrMessageDecoder`]；事件里的
//!   [`abs_denco::message::ValueRef`] 借用产品机 scratch，只在本次
//!   `on_event` 内有效；
//! * 编码：把 [`abs_denco::message::TrMessageEncoder`] 产生的动作写成紧凑
//!   JSON，并用 [`abs_denco::message::EncodeAck`] 回报推进。
//!
//! 1 字节窗口与 sync/async 驱动共用同一个产品机类型；容器栈、逗号状态、
//! 字段名/变体名 decoder、`null` 匹配进度与累计偏移都在 [`JsonDecodeState`]
//! 里跨 `feed` 保留。enum 统一写成 2 元数组 `["VariantName", payload]`，
//! `Unit` 的 payload 为 `null`。
//!
//! 动态协议（[`abs_denco::message::DecodeAction::NeedAny`] /
//! `NeedAnyElemOrEnd` / `NeedAnyEntryOrEnd`）与 `TokenEvent::SourceSpan` 由产品机
//! 无条件支持：动态动作下在值事件前发累计字节偏移 span（容器 begin/end 与动态
//! map key 均带 span），typed 动作不发；编码侧接受 `EncodeValue` 的借用与 owned
//! 变体（owned 数据由编码状态跨 `feed` 持有），并把 `EncodeAction::Fail` 映射为
//! [`crate::JsonEncodeKind::Message`]。
//!
//! 用户入口（derive 方案 A）由 [`JsonDecoder`] / [`JsonEncoder`] 提供：它们把
//! parser/generator、产品机状态与格式配置打包成 `TrDecoder`/`TrEncoder`；
//! raw 机器 [`JsonMessageDecoder`] / [`JsonMessageEncoder`] 保留给驱动、测试与
//! 高级用法。

//! 叶子值联合：parser 返回
//! [`abs_denco::message::DecodeAction::NeedValueOneOf`] /
//! [`abs_denco::message::ElemKind::ValueOneOf`] 时，产品机只 peek 首个非空白
//! 字符，用 `one_of_` 的分类表在[`abs_denco::message::TokenKindMask`] 内收敛到
//! concrete kind，再复用既有 leaf codec。整数族有多个候选时先按 `u128` / `i128`
//! 宽 codec 解码一次，再按 `TokenKind` 声明顺序做值域 first-fit（`U16|U32`：
//! 300 → `U16`、70000 → `U32`）；整数与浮点混合、非整数族的 wire 歧义与非法
//! 首字符报 `UnexpectedToken`。1 字节窗口无需预喂首字节。

mod config_;
mod decode_;
mod encode_;
mod error_;
mod leaf_;
mod one_of_;
mod wrapper_;

pub use config_::JsonFormatConfig;
pub use decode_::{JsonDecodeState, JsonMessageDecoder};
pub use encode_::{JsonEncodeState, JsonMessageEncoder};
pub use error_::{JsonMessageDecodeError, JsonMessageDecodeKind};
pub use wrapper_::{JsonDecoder, JsonEncoder};
