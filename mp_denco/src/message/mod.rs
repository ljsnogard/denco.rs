//! MP 复合层（消息层）产品机：把 MessagePack token 层与
//! `abs_denco::message` 的 parser/generator trait 组装起来。
//!
//! 本模块是 **additive**：不改旧 `de` / `en` / `ctx` 用户类型层 API。产品机是
//! 唯一知道窗口与累计偏移/写出量的层：
//!
//! * 解码：把 MP 字节解析成语义 [`abs_denco::message::TokenEvent`] 喂给
//!   [`abs_denco::message::TrMessageDecoder`]；事件里的
//!   [`abs_denco::message::ValueRef`] 借用产品机 scratch，只在本次
//!   `on_event` 内有效；
//! * 编码：把 [`abs_denco::message::TrMessageEncoder`] 产生的动作写成 MP 字节，
//!   并用 [`abs_denco::message::EncodeAck`] 回报推进。
//!
//! 1 字节窗口与 sync/async 驱动共用同一个产品机类型；多字节容器头、固定宽度
//! tag 与 MP str 名的部分读入状态保存在 [`MpDecodeState`] 里，跨 `feed` 保留。
//!
//! struct 的 wire 布局由 [`MpFormatConfig`] 的 `layout` 选择：`MapTag`（map 头 +
//! 固定宽度 tag key）、`MapName`（map 头 + MP str 字段名 key）、`Array`（array
//! 头 + 位置 key）；enum 的 variant 标识由同一配置的 `variant`
//! （[`MpVariantRepr`]）选择：`Tagged`（默认，固定宽度整数 tag）、`NameArray`
//! （MP str variant 名）、`IndexMin`（最小编码整数索引）。`OptionRepr` 等消息
//! 语义策略同属该配置。
//!
//! 注意：`Tagged` 之外的 variant 表示不使用 `TagWidth`；此时 derive 的
//! `TAG_WIDTH`（以及动作里的 `tag_width`/`key_width`）只约束 `MapTag` 布局与
//! struct-variant 的字段 key，不再约束 variant 标识的 wire 宽度。
//!
//! 用户入口（derive 方案 A）由 [`MpDecoder`] / [`MpEncoder`] 提供：它们把
//! parser/generator、产品机状态与格式配置打包成 `TrDecoder`/`TrEncoder`；
//! raw 机器 [`MpMessageDecoder`] / [`MpMessageEncoder`] 保留给驱动、测试与
//! 高级用法。

mod config_;
mod decode_;
mod encode_;
mod error_;
mod leaf_;
mod wrapper_;

pub use config_::{MpFormatConfig, MpStructLayout, MpVariantRepr};
pub use decode_::{MpDecodeState, MpMessageDecoder};
pub use encode_::{MpEncodeState, MpMessageEncoder};
pub use error_::{MpMessageDecodeError, MpMessageDecodeKind};
pub use wrapper_::{MpDecoder, MpEncoder};
