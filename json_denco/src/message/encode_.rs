//! JSON 复合层编码产品机：把 `abs_denco::message::TrMessageEncoder` 的动作写成
//! JSON 字节。
//!
//! generator 逐条产生 [`EncodeAction`]（真实 cursor/状态机，不预生成计划）；
//! 产品机把**当前一个**动作物化成字节序列并跨窗口/feed 续写，动作完成后用
//! [`EncodeAck`] 回报，驱动 generator 推进。
//!
//! token 层按 [`ValueRef`] 变体选择叶子编码：`U64` 十进制、`String` 带 JSON
//! 转义、`Bytes` 编码为数字数组、`Null` 写 `null`；因此 `EncodeAction` 里的
//! `kind` 仅作为协议声明，不影响 JSON wire。字段顺序/未知/重复策略属于解码侧，
//! 编码由 generator 决定，故本模块不使用 `JsonFormatConfig.message`。

use alloc::vec::Vec;

use abs_denco::{
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
    message::{EncodeAck, EncodeAction, TrMessageEncoder, ValueRef},
};

use crate::{
    JsonEncodeError,
    en::{BytesEncoder, StrEncoder, U64Encoder},
};

use super::config_::JsonFormatConfig;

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

/// 叶子编码器：按 `ValueRef` 变体选择 JSON 编码。
enum LeafEncoder<'v> {
    U64(U64Encoder),
    Str(StrEncoder<'v>),
    Bytes(BytesEncoder<'v>),
    Null {
        pos_: usize,
    },
    /// P1 标量编码接入前的临时占位：遇到尚未实现的 `ValueRef` 变体时返回
    /// 明确错误，不静默写错字节。标量编码接入后删除该变体。
    Unsupported,
}

impl<'v> LeafEncoder<'v> {
    fn new_(value: ValueRef<'v>) -> Self {
        match value {
            ValueRef::U64(value) => LeafEncoder::U64(U64Encoder::new(value)),
            ValueRef::String(value) => LeafEncoder::Str(StrEncoder::new(value)),
            ValueRef::Bytes(value) => LeafEncoder::Bytes(BytesEncoder::new(value)),
            ValueRef::Null => LeafEncoder::Null { pos_: 0usize },
            _ => LeafEncoder::Unsupported,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, JsonEncodeError> {
        match self {
            LeafEncoder::U64(encoder) => encoder.machine().feed(tx),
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
            LeafEncoder::Unsupported => Err(JsonEncodeError::new_(
                crate::JsonEncodeKind::InvalidString,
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
    Leaf(LeafEncoder<'v>),
}

impl<'v> Part<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, JsonEncodeError> {
        match self {
            Part::Bytes(writer) => Ok(writer.feed_(tx)),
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

/// 串行写多个组成部分的 writer（动作字节 = 若干 part 顺序拼接）。
struct ChainWriter<'v> {
    parts_: [Option<Part<'v>>; 4usize],
    index_: usize,
}

impl<'v> ChainWriter<'v> {
    fn new_(parts: [Option<Part<'v>>; 4usize]) -> Self {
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
            match part.feed_(&mut tx[written..])? {
                EncodeTokenStatus::Progress {
                    written_: part_written,
                    needed_: needed,
                } => {
                    written += part_written;
                    return Ok(EncodeTokenStatus::Progress {
                        written_: written,
                        needed_: needed,
                    });
                }
                EncodeTokenStatus::Done {
                    written_: part_written,
                } => {
                    written += part_written;
                    self.index_ += 1usize;
                }
            }
        }
        Ok(EncodeTokenStatus::Done { written_: written })
    }
}

/// JSON 编码容器帧：记录已写出的字段/元素个数，用于逗号决策。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeFrame {
    Struct { entries_: usize },
    Seq { entries_: usize },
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

/// 把一个动作映射为 writer 与完成后应回报的 ack；`Done` 返回 `None`。
fn make_writer_<'v>(
    state_: &mut JsonEncodeState<'v>,
    action: EncodeAction<'v>,
) -> Option<(ChainWriter<'v>, EncodeAck)> {
    match action {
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
                ]),
                EncodeAck::StructBegin,
            ))
        }
        EncodeAction::WriteStructEnd => {
            state_.stack_.pop();
            Some((
                ChainWriter::new_([Some(Part::Bytes(ByteWriter::new_(b'}'))), None, None, None]),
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
                ]),
                EncodeAck::SeqBegin,
            ))
        }
        EncodeAction::WriteSeqEnd => {
            state_.stack_.pop();
            Some((
                ChainWriter::new_([Some(Part::Bytes(ByteWriter::new_(b']'))), None, None, None]),
                EncodeAck::SeqEnd,
            ))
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
                ]),
                EncodeAck::FieldBegin,
            ))
        }
        EncodeAction::WriteFieldEnd => Some((
            ChainWriter::new_([None, None, None, None]),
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
                ]),
                EncodeAck::Value,
            ))
        }
        EncodeAction::Done => None,
    }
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
            let Some((writer, ack)) = make_writer_(state_, generator_.next()) else {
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
