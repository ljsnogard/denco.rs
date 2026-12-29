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
//! 头 + 位置 key）。
//!
//! enum 的表示由同一配置的 `enum_repr`（[`MpEnumRepr`]）三维正交决定：
//!
//! * 包裹 [`MpEnumWrap`]：`Array2`（`[id, payload]`）、`Map1`
//!   （`{id: payload}`）、`Bare`（id 后直接跟 payload）、`Auto`（解码按首字节
//!   识别；编码报 [`MpEncodeKind::UnsupportedEnumAuto`](crate::MpEncodeKind::UnsupportedEnumAuto)）；
//! * 标识 [`MpEnumIdentity`]：`Tagged`（默认，固定宽度整数 tag）、`Name`
//!   （MP str variant 名）、`IndexMin`（最小编码整数索引）、`Auto`（解码按标识
//!   token 识别）；
//! * unit payload [`MpUnitPayload`]：`Null`/`EmptyArray`/`EmptyMap`（留在包裹内）
//!   或 `Bare`（unit variant 脱出包裹只写标识，即 rmp-serde 的 H 形状）。
//!
//! 编解码**不对称**（细节见 [`MpEnumRepr`] / [`MpUnitPayload`] / [`MpEnumWrap`]）：
//!
//! * `unit` 轴只影响编码；解码时 Wrapped 形状的 unit payload 宽容接受
//!   `nil` / `[]` / `{}`（与 pin 的 `unit` 取值无关），非空容器报
//!   `Token(InvalidTag)`；`unit = Bare` 时还接受裸标识。JSON 产品机与此相反：
//!   JSON unit 只接受 `null`；
//! * `wrap = Bare` 的 payload variant 是「标识 + payload」两个 MP 值，不是单个
//!   自定界值：父 struct 用 `UnknownPolicy::Skip` / `DuplicatePolicy::{First,Last}`
//!   跳读未知/重复字段值时会错位报错（`unit = Bare` 只写标识，不受影响）。
//!
//! 默认 [`MpEnumRepr::tagged`]（`{Array2, Tagged, Null}`）保持 denco 既有 wire。
//! [`MpVariantRepr`] 与 `with_variant_repr`/`array_compat`/`map_name_compat` 保留为
//! 兼容 preset（映射到 `{Array2, *, Null}`）。`OptionRepr` 等消息语义策略同属该
//! 配置。
//!
//! 注意：`Tagged` 之外的 variant 表示不使用 `TagWidth`；此时 derive 的
//! `TAG_WIDTH`（以及动作里的 `tag_width`/`key_width`）只约束 `MapTag` 布局与
//! struct-variant 的字段 key，不再约束 variant 标识的 wire 宽度。
//!
//! # Breaking（0.x 接受）
//!
//! `MpFormatConfig` 的公开字段由阶段 1 的 `variant: MpVariantRepr` 替换为单一
//! `enum_repr: MpEnumRepr`；结构体字面量构造者需改字段。`MpVariantRepr` 类型与
//! `with_variant_repr` 等兼容入口保留，旧用法（`with_variant_repr`）行为不变。
//!
//! 用户入口（derive 方案 A）由 [`MpDecoder`] / [`MpEncoder`] 提供：它们把
//! parser/generator、产品机状态与格式配置打包成 `TrDecoder`/`TrEncoder`；
//! raw 机器 [`MpMessageDecoder`] / [`MpMessageEncoder`] 保留给驱动、测试与
//! 高级用法。
//! 叶子值联合：parser 返回
//! [`abs_denco::message::DecodeAction::NeedValueOneOf`] /
//! [`abs_denco::message::ElemKind::ValueOneOf`] 时，产品机只 peek 首 tag，用
//! `one_of_` 的分类表在[`abs_denco::message::TokenKindMask`] 内收敛到 concrete
//! kind，再复用既有 leaf codec。整数族有多个候选时先按族内最宽 codec 解码一次
//! （无符号 tag → `u64`、有符号 tag → `i64`），再按 `TokenKind` 声明顺序做值域
//! first-fit（`U16|U32`：300 → `U16`、70000 → `U32`）；非整数族的 wire 歧义与
//! 非法 tag 报 `UnexpectedToken`。1 字节窗口无需预喂首字节。
//!
//! # 动态动作与 owned 编码（v0.3）
//!
//! 动态动作（`DecodeAction::NeedAny` / `NeedAnyElemOrEnd` / `NeedAnyEntryOrEnd`）
//! 与 `TokenEvent::SourceSpan` 由手写动态状态机（`Value` / `Recording` / 回溯
//! 适配器）使用，**协议支持无条件存在**（不依赖 `dynamic` feature）：
//!
//! * `NeedAny` 按首字节读取任意标量（发 concrete [`TokenKind`](abs_denco::message::TokenKind)：
//!   MP 整数按 wire tag 宽度）/ 显式 null（发 `TokenEvent::Null`）/ array
//!   （`SeqBegin`）/ map（`MapBegin`）；typed parser 不构造这些动作；
//! * 动态动作下在值事件前发 `TokenEvent::SourceSpan`（绝对累计字节偏移）：标量 /
//!   nil 发完整 `[start, end)`，容器 begin 发 `{start, start}`，容器结束前发
//!   `{end_offset, end_offset}`；typed 动作不发；
//! * 动态 map 的 key 接受任意标量，复合 key 报
//!   [`MpMessageDecodeKind::UnsupportedMapKey`]；
//! * 编码侧 `EncodeAction::Fail` 转成 [`MpEncodeKind::Message`](crate::MpEncodeKind::Message)，
//!   `EncodeValue::OwnedString` / `OwnedBytes` 由编码状态持有直到跨 feed 写完。

mod config_;
mod decode_;
mod encode_;
mod error_;
mod leaf_;
mod one_of_;
mod wrapper_;

pub use config_::{
    MpEnumIdentity, MpEnumRepr, MpEnumWrap, MpFormatConfig, MpStructLayout, MpUnitPayload,
    MpVariantRepr,
};
pub use decode_::{MpDecodeState, MpMessageDecoder};
pub use encode_::{MpEncodeState, MpMessageEncoder};
pub use error_::{MpMessageDecodeError, MpMessageDecodeKind};
pub use wrapper_::{MpDecoder, MpEncoder};
