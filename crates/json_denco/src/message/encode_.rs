//! JSON 复合层编码产品机：把 `abs_denco::message::TrMessageEncoder` 的动作写成
//! JSON 字节。
//!
//! generator 逐条产生 [`EncodeAction`]（真实 cursor/状态机，不预生成计划）；
//! 产品机把**当前一个**动作物化成字节序列并跨窗口/feed 续写，动作完成后用
//! [`EncodeAck`] 回报，驱动 generator 推进。
//!
//! token 层按 [`EncodeValue`] 变体选择叶子编码：`U64`（以及 `U8`..`U32`）十进制、
//! `U128` / `I8`..`I128` 十进制预渲染（`i128::MIN` 正确）、`F32`/`F64` 最短往返
//! 文本（NaN/±Inf 报 `UnsupportedFloat`）、`Bool` 写 `true`/`false`、`Char` 写
//! JSON 字符串、`String` 带 JSON 转义、`Bytes` 编码为数字数组、`Null` 写 `null`；
//! `OwnedString` / `OwnedBytes` 走同一套编码器，但数据由 [`LeafEncoder`] 自己持有，
//! 因此适配器合成的 owned 数据可以跨 `feed` 持有到写入完成。因此 `EncodeAction`
//! 里的 `kind` 仅作为协议声明，不影响 JSON wire。字段顺序/未知/重复策略属于解码
//! 侧，编码由 generator 决定，故本模块不使用 `JsonFormatConfig.message`。
//!
//! generator 侧错误经 [`EncodeAction::Fail`] 上报，产品机把它转换成
//! [`JsonEncodeKind::Message`]（附件保留在 [`abs_denco::message::TrMessageError`] 上）。

use alloc::vec::Vec;

use abs_denco::{
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
    message::{EncodeAck, EncodeAction, EncodeValue, TokenKind, TrMessageEncoder},
};

use crate::{
    JsonEncodeError, JsonEncodeKind,
    en::{BytesEncoder, StrEncoder, U64Encoder},
};

use super::{
    config_::JsonFormatConfig,
    leaf_::{TextWriter, char_text_, float32_text_, float64_text_, signed_text_, unsigned_text_},
};

/// 单个 token writer 的推进结果（`written_` 相对本次写入切片）。
enum EncodeTokenStatus {
    Progress { written_: usize, needed_: usize },
    Done { written_: usize },
}

/// 单字节 token（`{`/`}`/`[`/`]`/`,`/`:`）。
struct ByteWriter {
    byte_: u8,
    pos_: usize,
}

impl ByteWriter {
    fn new_(byte: u8) -> Self {
        ByteWriter {
            byte_: byte,
            pos_: 0usize,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> EncodeTokenStatus {
        if self.pos_ == 1usize {
            return EncodeTokenStatus::Done { written_: 0usize };
        }
        if tx.is_empty() {
            return EncodeTokenStatus::Progress {
                written_: 0usize,
                needed_: 1usize,
            };
        }
        tx[0] = self.byte_;
        self.pos_ = 1usize;
        EncodeTokenStatus::Done { written_: 1usize }
    }
}

/// 叶子编码器：按 [`EncodeValue`] 变体选择 JSON 编码。
///
/// `u8`..=`u64` 交给既有 [`U64Encoder`]（提升到 `u64`）；`u128`、`i8`..=`i128`、
/// `f32`/`f64`、`bool`、`char` 使用 [`TextWriter`] 预渲染文本（见
/// [`super::leaf_`]）；`String` / `Bytes` / `Null` 沿用既有 codec；`OwnedString` /
/// `OwnedBytes` 同样走 [`StrEncoder`] / [`BytesEncoder`]，只是数据由编码器自己持有
/// （跨 `feed` 有效）。
enum LeafEncoder<'v> {
    U64(U64Encoder),
    /// 预渲染好的标量文本（十进制整数 / 最短往返浮点 / 布尔字面量 / JSON 字符串）。
    Text(TextWriter),
    Str(StrEncoder<'v>),
    Bytes(BytesEncoder<'v>),
    Null {
        pos_: usize,
    },
    /// JSON 无法表示的浮点（NaN / ±Inf）：写出时返回 `UnsupportedFloat`。
    UnsupportedFloat,
}

impl<'v> LeafEncoder<'v> {
    fn new_(value: EncodeValue<'v>) -> Self {
        match value {
            EncodeValue::U8(value) => LeafEncoder::U64(U64Encoder::new(u64::from(value))),
            EncodeValue::U16(value) => LeafEncoder::U64(U64Encoder::new(u64::from(value))),
            EncodeValue::U32(value) => LeafEncoder::U64(U64Encoder::new(u64::from(value))),
            EncodeValue::U64(value) => LeafEncoder::U64(U64Encoder::new(value)),
            EncodeValue::U128(value) => LeafEncoder::Text(TextWriter::new_(unsigned_text_(value))),
            EncodeValue::I8(value) => {
                LeafEncoder::Text(TextWriter::new_(signed_text_(i128::from(value))))
            }
            EncodeValue::I16(value) => {
                LeafEncoder::Text(TextWriter::new_(signed_text_(i128::from(value))))
            }
            EncodeValue::I32(value) => {
                LeafEncoder::Text(TextWriter::new_(signed_text_(i128::from(value))))
            }
            EncodeValue::I64(value) => {
                LeafEncoder::Text(TextWriter::new_(signed_text_(i128::from(value))))
            }
            EncodeValue::I128(value) => LeafEncoder::Text(TextWriter::new_(signed_text_(value))),
            EncodeValue::F32(value) => match float32_text_(value) {
                Ok(text) => LeafEncoder::Text(TextWriter::new_(text)),
                Err(_) => LeafEncoder::UnsupportedFloat,
            },
            EncodeValue::F64(value) => match float64_text_(value) {
                Ok(text) => LeafEncoder::Text(TextWriter::new_(text)),
                Err(_) => LeafEncoder::UnsupportedFloat,
            },
            EncodeValue::Bool(value) => {
                let literal_: &[u8] = if value { b"true" } else { b"false" };
                LeafEncoder::Text(TextWriter::new_(literal_.to_vec()))
            }
            EncodeValue::Char(value) => LeafEncoder::Text(TextWriter::new_(char_text_(value))),
            EncodeValue::String(value) => LeafEncoder::Str(StrEncoder::new(value)),
            EncodeValue::Bytes(value) => LeafEncoder::Bytes(BytesEncoder::new(value)),
            EncodeValue::OwnedString(value) => LeafEncoder::Str(StrEncoder::new_owned(value)),
            EncodeValue::OwnedBytes(value) => LeafEncoder::Bytes(BytesEncoder::new_owned(value)),
            EncodeValue::Null => LeafEncoder::Null { pos_: 0usize },
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, JsonEncodeError> {
        match self {
            LeafEncoder::U64(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Text(writer) => writer.feed_(tx),
            LeafEncoder::Str(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Bytes(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Null { pos_ } => {
                let literal = b"null";
                if *pos_ >= literal.len() {
                    return Ok(EncodeMachineStatus::Success {
                        written: 0usize,
                        sum: literal.len(),
                    });
                }
                if tx.is_empty() {
                    return Ok(EncodeMachineStatus::Progress {
                        written: 0usize,
                        needed: literal.len() - *pos_,
                    });
                }
                let take = (literal.len() - *pos_).min(tx.len());
                tx[..take].copy_from_slice(&literal[*pos_..*pos_ + take]);
                *pos_ += take;
                if *pos_ == literal.len() {
                    Ok(EncodeMachineStatus::Success {
                        written: take,
                        sum: literal.len(),
                    })
                } else {
                    Ok(EncodeMachineStatus::Progress {
                        written: take,
                        needed: literal.len() - *pos_,
                    })
                }
            }
            LeafEncoder::UnsupportedFloat => Err(JsonEncodeError::new_(
                JsonEncodeKind::UnsupportedFloat,
                0usize,
                0usize,
            )),
        }
    }
}

/// 动作字节序列的一个组成部分。
enum Part<'v> {
    Bytes(ByteWriter),
    Str(StrEncoder<'v>),
    /// 预渲染好的文本（自由 map 的整数 key 十进制数字，不含引号）。
    Text(TextWriter),
    Leaf(LeafEncoder<'v>),
}

impl<'v> Part<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, JsonEncodeError> {
        match self {
            Part::Bytes(writer) => Ok(writer.feed_(tx)),
            Part::Text(writer) => match writer.feed_(tx) {
                Ok(EncodeMachineStatus::Progress { written, needed }) => {
                    Ok(EncodeTokenStatus::Progress {
                        written_: written,
                        needed_: needed,
                    })
                }
                Ok(EncodeMachineStatus::Success { written, .. }) => {
                    Ok(EncodeTokenStatus::Done { written_: written })
                }
                Err(error) => Err(error),
            },
            Part::Str(encoder) => match encoder.machine().feed(tx) {
                Ok(EncodeMachineStatus::Progress { written, needed }) => {
                    Ok(EncodeTokenStatus::Progress {
                        written_: written,
                        needed_: needed,
                    })
                }
                Ok(EncodeMachineStatus::Success { written, .. }) => {
                    Ok(EncodeTokenStatus::Done { written_: written })
                }
                Err(error) => Err(error),
            },
            Part::Leaf(encoder) => match encoder.feed_(tx) {
                Ok(EncodeMachineStatus::Progress { written, needed }) => {
                    Ok(EncodeTokenStatus::Progress {
                        written_: written,
                        needed_: needed,
                    })
                }
                Ok(EncodeMachineStatus::Success { written, .. }) => {
                    Ok(EncodeTokenStatus::Done { written_: written })
                }
                Err(error) => Err(error),
            },
        }
    }
}

/// 单个动作最多可拼接的 part 数（entry 头需要逗号 + 引号 + 文本 + 引号 +
/// 冒号 + leaf value 共 6 个）。
const CHAIN_PARTS: usize = 6usize;

/// 串行写多个组成部分的 writer（动作字节 = 若干 part 顺序拼接）。
struct ChainWriter<'v> {
    parts_: [Option<Part<'v>>; CHAIN_PARTS],
    index_: usize,
}

impl<'v> ChainWriter<'v> {
    fn new_(parts: [Option<Part<'v>>; CHAIN_PARTS]) -> Self {
        ChainWriter {
            parts_: parts,
            index_: 0usize,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, JsonEncodeError> {
        let mut written = 0usize;
        while self.index_ < self.parts_.len() {
            let Some(part) = self.parts_[self.index_].as_mut() else {
                self.index_ += 1usize;
                continue;
            };
            let outcome = part.feed_(&mut tx[written..]);
            match outcome {
                Ok(EncodeTokenStatus::Progress {
                    written_: part_written,
                    needed_: needed,
                }) => {
                    written += part_written;
                    return Ok(EncodeTokenStatus::Progress {
                        written_: written,
                        needed_: needed,
                    });
                }
                Ok(EncodeTokenStatus::Done {
                    written_: part_written,
                }) => {
                    written += part_written;
                    self.index_ += 1usize;
                }
                // 子 part 的错误偏移只相对本 part；补上同一动作里已写出的字节。
                Err(error) => return Err(error.rebase_(written, 0usize)),
            }
        }
        Ok(EncodeTokenStatus::Done { written_: written })
    }
}

/// JSON 编码容器帧：记录已写出的字段/元素/entry 个数，用于逗号决策。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeFrame {
    Struct { entries_: usize },
    Seq { entries_: usize },
    Map { entries_: usize },
}

/// JSON 消息层编码状态：活跃 writer、容器栈与累计写出量。
///
/// # Examples
///
/// ```
/// use json_denco::message::JsonEncodeState;
///
/// let state = JsonEncodeState::new();
/// let default_state = JsonEncodeState::default();
/// // 两者都是空状态，可直接交给 `JsonMessageEncoder::new` 使用。
/// let _ = (state, default_state);
/// ```
pub struct JsonEncodeState<'v> {
    stack_: Vec<EncodeFrame>,
    active_: Option<(ChainWriter<'v>, EncodeAck)>,
    total_: usize,
}

impl<'v> JsonEncodeState<'v> {
    /// 创建一个空的编码状态。
    pub fn new() -> Self {
        JsonEncodeState {
            stack_: Vec::new(),
            active_: None,
            total_: 0usize,
        }
    }
}

impl Default for JsonEncodeState<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// 父容器是「已有元素的 seq」时需要前导逗号（子容器 / 元素）。
fn leading_comma_(state_: &JsonEncodeState<'_>) -> bool {
    matches!(
        state_.stack_.last(),
        Some(EncodeFrame::Seq { entries_ }) if *entries_ > 0usize
    )
}

/// 当前 struct 已有字段时需要前导逗号（字段头）。
fn field_comma_(state_: &JsonEncodeState<'_>) -> bool {
    matches!(
        state_.stack_.last(),
        Some(EncodeFrame::Struct { entries_ }) if *entries_ > 0usize
    )
}

/// 父 seq 计数 +1（本容器/值成为其一个元素）。
fn bump_parent_seq_(state_: &mut JsonEncodeState<'_>) {
    if let Some(EncodeFrame::Seq { entries_ }) = state_.stack_.last_mut() {
        *entries_ += 1usize;
    }
}

/// 当前 struct 计数 +1（写入一个字段头）。
fn bump_struct_(state_: &mut JsonEncodeState<'_>) {
    if let Some(EncodeFrame::Struct { entries_ }) = state_.stack_.last_mut() {
        *entries_ += 1usize;
    }
}

/// 构造可选的逗号 part。
fn comma_part_(needed: bool) -> Option<Part<'static>> {
    if needed {
        Some(Part::Bytes(ByteWriter::new_(b',')))
    } else {
        None
    }
}

/// 当前 map 已有 entry 时需要前导逗号（entry 头）。
fn map_comma_(state_: &JsonEncodeState<'_>) -> bool {
    matches!(
        state_.stack_.last(),
        Some(EncodeFrame::Map { entries_ }) if *entries_ > 0usize
    )
}

/// 当前 map 计数 +1（写入一个 entry 头）。
fn bump_map_(state_: &mut JsonEncodeState<'_>) {
    if let Some(EncodeFrame::Map { entries_ }) = state_.stack_.last_mut() {
        *entries_ += 1usize;
    }
}

/// 自由 map 的 key kind 是否受 JSON 对象模型支持：只有 `String` 与整数 kind。
///
/// bool / char / float / unit / `Bytes` 作为 key 在写出前报
/// [`JsonEncodeKind::UnsupportedMapKey`]。
fn map_key_supported_(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::String
            | TokenKind::U8
            | TokenKind::U16
            | TokenKind::U32
            | TokenKind::U64
            | TokenKind::U128
            | TokenKind::I8
            | TokenKind::I16
            | TokenKind::I32
            | TokenKind::I64
            | TokenKind::I128
    )
}

/// 构造「不支持 map key kind」错误（尚未写出字节）。
fn unsupported_map_key_() -> JsonEncodeError {
    JsonEncodeError::new_(JsonEncodeKind::UnsupportedMapKey, 0usize, 0usize)
}

/// 整数 key 的十进制文本；`value` 不是整数变体时返回 `None`（防御路径）。
fn integer_key_text_(value: &EncodeValue<'_>) -> Option<Vec<u8>> {
    match value {
        EncodeValue::U8(value) => Some(unsigned_text_(u128::from(*value))),
        EncodeValue::U16(value) => Some(unsigned_text_(u128::from(*value))),
        EncodeValue::U32(value) => Some(unsigned_text_(u128::from(*value))),
        EncodeValue::U64(value) => Some(unsigned_text_(u128::from(*value))),
        EncodeValue::U128(value) => Some(unsigned_text_(*value)),
        EncodeValue::I8(value) => Some(signed_text_(i128::from(*value))),
        EncodeValue::I16(value) => Some(signed_text_(i128::from(*value))),
        EncodeValue::I32(value) => Some(signed_text_(i128::from(*value))),
        EncodeValue::I64(value) => Some(signed_text_(i128::from(*value))),
        EncodeValue::I128(value) => Some(signed_text_(*value)),
        _ => None,
    }
}

/// 构造 entry 头 parts：可选逗号 + JSON 双引号 key（整数为十进制文本）+ 冒号。
fn make_entry_head_<'v>(
    comma: bool,
    kind: TokenKind,
    value: EncodeValue<'v>,
) -> Result<[Option<Part<'v>>; CHAIN_PARTS], JsonEncodeError> {
    if !map_key_supported_(kind) {
        return Err(unsupported_map_key_());
    }
    let mut parts: [Option<Part<'v>>; CHAIN_PARTS] = [None, None, None, None, None, None];
    parts[0] = comma_part_(comma);
    match value {
        EncodeValue::String(text) if kind == TokenKind::String => {
            parts[1] = Some(Part::Str(StrEncoder::new(text)));
            parts[2] = Some(Part::Bytes(ByteWriter::new_(b':')));
        }
        EncodeValue::OwnedString(text) if kind == TokenKind::String => {
            parts[1] = Some(Part::Str(StrEncoder::new_owned(text)));
            parts[2] = Some(Part::Bytes(ByteWriter::new_(b':')));
        }
        EncodeValue::String(_) | EncodeValue::OwnedString(_) => {
            return Err(unsupported_map_key_());
        }
        other => {
            let Some(text) = integer_key_text_(&other) else {
                return Err(unsupported_map_key_());
            };
            parts[1] = Some(Part::Bytes(ByteWriter::new_(b'"')));
            parts[2] = Some(Part::Text(TextWriter::new_(text)));
            parts[3] = Some(Part::Bytes(ByteWriter::new_(b'"')));
            parts[4] = Some(Part::Bytes(ByteWriter::new_(b':')));
        }
    }
    Ok(parts)
}

/// 把一个动作映射为 writer 与完成后应回报的 ack；`Done` 返回 `None`。
///
/// 自由 map 的 key kind 不受 JSON 对象模型支持时返回
/// [`JsonEncodeKind::UnsupportedMapKey`]；错误偏移由产品机按当前 feed 已写出量
/// 补齐。
fn make_writer_<'v>(
    state_: &mut JsonEncodeState<'v>,
    action: EncodeAction<'v>,
) -> Result<Option<(ChainWriter<'v>, EncodeAck)>, JsonEncodeError> {
    let mapped = match action {
        EncodeAction::WriteStructBegin { .. } => {
            let comma = leading_comma_(state_);
            bump_parent_seq_(state_);
            state_.stack_.push(EncodeFrame::Struct { entries_: 0usize });
            Some((
                ChainWriter::new_([
                    comma_part_(comma),
                    Some(Part::Bytes(ByteWriter::new_(b'{'))),
                    None,
                    None,
                    None,
                    None,
                ]),
                EncodeAck::StructBegin,
            ))
        }
        EncodeAction::WriteStructEnd => {
            state_.stack_.pop();
            Some((
                ChainWriter::new_([
                    Some(Part::Bytes(ByteWriter::new_(b'}'))),
                    None,
                    None,
                    None,
                    None,
                    None,
                ]),
                EncodeAck::StructEnd,
            ))
        }
        EncodeAction::WriteSeqBegin { .. } => {
            let comma = leading_comma_(state_);
            bump_parent_seq_(state_);
            state_.stack_.push(EncodeFrame::Seq { entries_: 0usize });
            Some((
                ChainWriter::new_([
                    comma_part_(comma),
                    Some(Part::Bytes(ByteWriter::new_(b'['))),
                    None,
                    None,
                    None,
                    None,
                ]),
                EncodeAck::SeqBegin,
            ))
        }
        EncodeAction::WriteSeqEnd => {
            state_.stack_.pop();
            Some((
                ChainWriter::new_([
                    Some(Part::Bytes(ByteWriter::new_(b']'))),
                    None,
                    None,
                    None,
                    None,
                    None,
                ]),
                EncodeAck::SeqEnd,
            ))
        }
        // enum 头/尾在 JSON 上与 seq 头/尾完全同形（JSON wire 保持
        // `["Variant", payload]`），只是 ack 不同。
        EncodeAction::WriteEnumHead { .. } => {
            let comma = leading_comma_(state_);
            bump_parent_seq_(state_);
            state_.stack_.push(EncodeFrame::Seq { entries_: 0usize });
            Some((
                ChainWriter::new_([
                    comma_part_(comma),
                    Some(Part::Bytes(ByteWriter::new_(b'['))),
                    None,
                    None,
                    None,
                    None,
                ]),
                EncodeAck::EnumHead,
            ))
        }
        EncodeAction::WriteEnumEnd => {
            state_.stack_.pop();
            Some((
                ChainWriter::new_([
                    Some(Part::Bytes(ByteWriter::new_(b']'))),
                    None,
                    None,
                    None,
                    None,
                    None,
                ]),
                EncodeAck::EnumEnd,
            ))
        }
        EncodeAction::WriteMapBegin { .. } => {
            let comma = leading_comma_(state_);
            bump_parent_seq_(state_);
            state_.stack_.push(EncodeFrame::Map { entries_: 0usize });
            Some((
                ChainWriter::new_([
                    comma_part_(comma),
                    Some(Part::Bytes(ByteWriter::new_(b'{'))),
                    None,
                    None,
                    None,
                    None,
                ]),
                EncodeAck::MapBegin,
            ))
        }
        EncodeAction::WriteMapEnd => {
            state_.stack_.pop();
            Some((
                ChainWriter::new_([
                    Some(Part::Bytes(ByteWriter::new_(b'}'))),
                    None,
                    None,
                    None,
                    None,
                    None,
                ]),
                EncodeAck::MapEnd,
            ))
        }
        EncodeAction::WriteEntryBegin { kind, value } => {
            let comma = map_comma_(state_);
            bump_map_(state_);
            let parts = make_entry_head_(comma, kind, value)?;
            Some((ChainWriter::new_(parts), EncodeAck::EntryBegin))
        }
        // JSON 对象 key 恒为字符串；无 tag 联合（自定义 key 类型）无法双向区分
        // `"42"` 与 `42`，与解码侧一致地在写出前报 `UnsupportedMapKey`。
        EncodeAction::WriteEntryBeginOneOf { .. } => {
            return Err(unsupported_map_key_());
        }
        // JSON 的 entry 收尾无字节输出：只有 ack 推进。
        EncodeAction::WriteEntryEnd => Some((
            ChainWriter::new_([None, None, None, None, None, None]),
            EncodeAck::EntryEnd,
        )),
        EncodeAction::WriteEntry {
            key_kind,
            key,
            value,
            ..
        } => {
            let comma = map_comma_(state_);
            bump_map_(state_);
            let mut parts = make_entry_head_(comma, key_kind, key)?;
            parts[5] = Some(Part::Leaf(LeafEncoder::new_(value)));
            Some((ChainWriter::new_(parts), EncodeAck::Entry))
        }
        EncodeAction::WriteVariantTag { name, .. } => {
            let comma = leading_comma_(state_);
            bump_parent_seq_(state_);
            Some((
                ChainWriter::new_([
                    comma_part_(comma),
                    Some(Part::Str(StrEncoder::new(name))),
                    None,
                    None,
                    None,
                    None,
                ]),
                EncodeAck::VariantTag,
            ))
        }
        EncodeAction::WriteFieldBegin { field, .. } => {
            let comma = field_comma_(state_);
            bump_struct_(state_);
            Some((
                ChainWriter::new_([
                    comma_part_(comma),
                    Some(Part::Str(StrEncoder::new(field.name))),
                    Some(Part::Bytes(ByteWriter::new_(b':'))),
                    None,
                    None,
                    None,
                ]),
                EncodeAck::FieldBegin,
            ))
        }
        EncodeAction::WriteFieldEnd => Some((
            ChainWriter::new_([None, None, None, None, None, None]),
            EncodeAck::FieldEnd,
        )),
        EncodeAction::WriteField { field, value, .. } => {
            let comma = field_comma_(state_);
            bump_struct_(state_);
            Some((
                ChainWriter::new_([
                    comma_part_(comma),
                    Some(Part::Str(StrEncoder::new(field.name))),
                    Some(Part::Bytes(ByteWriter::new_(b':'))),
                    Some(Part::Leaf(LeafEncoder::new_(value))),
                    None,
                    None,
                ]),
                EncodeAck::Field,
            ))
        }
        EncodeAction::WriteValue { value, .. } => {
            let comma = leading_comma_(state_);
            bump_parent_seq_(state_);
            Some((
                ChainWriter::new_([
                    comma_part_(comma),
                    Some(Part::Leaf(LeafEncoder::new_(value))),
                    None,
                    None,
                    None,
                    None,
                ]),
                EncodeAck::Value,
            ))
        }
        // generator 侧错误通道：转成消息层编码错误（附件保留在 `TrMessageError`
        // 上），错误位置由调用方按当前 feed 已写出量补齐。
        EncodeAction::Fail(error) => {
            return Err(JsonEncodeError::new_(
                JsonEncodeKind::Message(error),
                0usize,
                0usize,
            ));
        }
        EncodeAction::Done => None,
    };
    Ok(mapped)
}

/// 泛型化的 JSON 编码产品机：generator 引用 + token 层状态。
///
/// 产品机是唯一知道窗口与累计写出量的层；`G` 只产生语义动作并接收 ack。
/// `config` 参数保留与解码对称：JSON 编码侧由 generator 决定 `Option` 字段是否
/// 出现，不消费 `message` 策略。
pub struct JsonMessageEncoder<'a, 'v, G: TrMessageEncoder<'v>> {
    generator_: &'a mut G,
    state_: &'a mut JsonEncodeState<'v>,
}

impl<'a, 'v, G: TrMessageEncoder<'v>> JsonMessageEncoder<'a, 'v, G> {
    /// 用 generator、编码状态与 JSON 格式配置构造产品机。
    pub fn new(
        generator: &'a mut G,
        state: &'a mut JsonEncodeState<'v>,
        config: &'a JsonFormatConfig,
    ) -> Self {
        // JSON 编码不消费 message 策略（generator 权威）；显式忽略以保持签名对称。
        let _ = config;
        JsonMessageEncoder {
            generator_: generator,
            state_: state,
        }
    }
}

impl<'v, G: TrMessageEncoder<'v>> TrEncodeMachine for JsonMessageEncoder<'_, 'v, G> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let generator_ = &mut *self.generator_;
        let state_ = &mut *self.state_;
        let mut written = 0usize;
        loop {
            if state_.active_.is_some() {
                let status = match state_.active_.as_mut() {
                    Some((writer, _)) => writer.feed_(&mut tx[written..]),
                    None => continue,
                };
                match status {
                    Ok(EncodeTokenStatus::Progress {
                        written_: token_written,
                        needed_: needed,
                    }) => {
                        written += token_written;
                        state_.total_ += written;
                        return Ok(EncodeMachineStatus::Progress { written, needed });
                    }
                    Ok(EncodeTokenStatus::Done {
                        written_: token_written,
                    }) => {
                        written += token_written;
                        let Some((_, ack)) = state_.active_.take() else {
                            continue;
                        };
                        generator_.ack(ack);
                        continue;
                    }
                    Err(error) => {
                        let absolute_written = written + error.written();
                        return Err(JsonEncodeError::new_(
                            error.kind(),
                            absolute_written,
                            state_.total_ + absolute_written,
                        ));
                    }
                }
            }
            let mapped = match make_writer_(state_, generator_.next()) {
                Ok(mapped) => mapped,
                Err(error) => return Err(error.rebase_(written, state_.total_ + written)),
            };
            let Some((writer, ack)) = mapped else {
                state_.total_ += written;
                return Ok(EncodeMachineStatus::Success {
                    written,
                    sum: state_.total_,
                });
            };
            state_.active_ = Some((writer, ack));
        }
    }
}
