//! 适配器内部共用的动作 / 事件映射辅助。
//!
//! 本模块不导出到公共 API：只供 `message::adapters` 下的组合器复用动作换算，
//! 避免每个容器适配器重复实现「子机起始动作 → 元素位置请求」映射。

use crate::message::{DecodeAction, ElemKind, EncodeAck, EncodeAction, TrMessageError};

/// 把子机 `start()` 动作转换为序列元素位置的 [`DecodeAction::NeedElemOrEnd`] 请求。
///
/// 容器适配器（[`Vec`](super::Vec) / [`BTreeSet`](super::BTreeSet) / 数组 / 元组）
/// 统一走本函数：
///
/// - 容器开始动作（含 `...OrNull` 析取）映射为对应的 [`ElemKind`]；
/// - 叶子动作映射为 [`ElemKind::Value`] / [`ElemKind::ValueOneOf`]；
/// - `allow_null` 恒为 `true`：元素适配器可能是 `Option<A>`，而 `Option` 的 leaf
///   起始动作与普通叶子相同（例如 `NeedValue { kind: String }`），容器无法从动作
///   上区分元素是否可选。非可选元素收到显式 null 时由元素子机在 `on_event` 中
///   报 [`TrMessageError::WrongType`] / [`TrMessageError::UnexpectedToken`]；可选
///   元素由 `Option` 适配器把 null 消费为 `None`。
///
/// 无法映射为元素形态的动作（例如 `Done`、`NeedFieldOrEnd`）返回
/// [`TrMessageError::UnexpectedToken`]。
pub(crate) fn elem_or_end_request_(action: DecodeAction) -> Result<DecodeAction, TrMessageError> {
    let elem = match action {
        DecodeAction::NeedStructBegin { key_width }
        | DecodeAction::NeedStructBeginOrNull { key_width } => ElemKind::Struct { key_width },
        DecodeAction::NeedSeqBegin | DecodeAction::NeedSeqBeginOrNull => ElemKind::Seq,
        DecodeAction::NeedMapBegin | DecodeAction::NeedMapBeginOrNull => ElemKind::Map,
        DecodeAction::NeedEnumHead | DecodeAction::NeedEnumHeadOrNull => ElemKind::Enum,
        DecodeAction::NeedValue { kind } => ElemKind::Value(kind),
        DecodeAction::NeedValueOneOf { kinds } => ElemKind::ValueOneOf(kinds),
        _ => return Err(TrMessageError::UnexpectedToken),
    };
    Ok(DecodeAction::NeedElemOrEnd {
        elem,
        allow_null: true,
    })
}

/// 返回一个编码动作对应的 [`EncodeAck`]；`Done` 与 `Fail` 没有 ack。
///
/// 供 owned 动作缓冲与重放 generator 在驱动 / 重放子 generator 时推进游标。
pub(crate) fn ack_for_action_(action: &EncodeAction<'_>) -> Option<EncodeAck> {
    match action {
        EncodeAction::WriteStructBegin { .. } => Some(EncodeAck::StructBegin),
        EncodeAction::WriteStructEnd => Some(EncodeAck::StructEnd),
        EncodeAction::WriteSeqBegin { .. } => Some(EncodeAck::SeqBegin),
        EncodeAction::WriteSeqEnd => Some(EncodeAck::SeqEnd),
        EncodeAction::WriteMapBegin { .. } => Some(EncodeAck::MapBegin),
        EncodeAction::WriteMapEnd => Some(EncodeAck::MapEnd),
        EncodeAction::WriteEntryBegin { .. } | EncodeAction::WriteEntryBeginOneOf { .. } => {
            Some(EncodeAck::EntryBegin)
        }
        EncodeAction::WriteEntryEnd => Some(EncodeAck::EntryEnd),
        EncodeAction::WriteEntry { .. } => Some(EncodeAck::Entry),
        EncodeAction::WriteVariantTag { .. } => Some(EncodeAck::VariantTag),
        EncodeAction::WriteEnumHead { .. } => Some(EncodeAck::EnumHead),
        EncodeAction::WriteEnumEnd => Some(EncodeAck::EnumEnd),
        EncodeAction::WriteFieldBegin { .. } => Some(EncodeAck::FieldBegin),
        EncodeAction::WriteFieldEnd => Some(EncodeAck::FieldEnd),
        EncodeAction::WriteField { .. } => Some(EncodeAck::Field),
        EncodeAction::WriteValue { .. } => Some(EncodeAck::Value),
        EncodeAction::Fail(_) | EncodeAction::Done => None,
    }
}
