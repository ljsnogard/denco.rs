use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::error_::{JsonEncodeError, JsonEncodeKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Open,
    Body,
    Close,
    Done,
}

/// `str` JSON 编码的持久状态。
struct StrEncodeState<'v> {
    value_: &'v [u8],
    pos_: usize,
    stage_: StrStage,
    total_: usize,
}

/// `str` 的 JSON 编码器。
///
/// 编码器只保存输入值引用与编码状态，不实现推进逻辑；推进由
/// [`StrEncodeMachine`] 完成。
pub struct StrEncoder<'v> {
    state_: StrEncodeState<'v>,
}

impl<'v> StrEncoder<'v> {
    /// 构造一个字符串编码器。
    pub fn new(value: &'v str) -> Self {
        StrEncoder {
            state_: StrEncodeState {
                value_: value.as_bytes(),
                pos_: 0,
                stage_: StrStage::Open,
                total_: 0,
            },
        }
    }
}

/// [`StrEncoder`] 的 sans-io 状态机。
///
/// 状态机借用编码器持有的 `StrEncodeState`；字符串切片、当前位置和阶段都由
/// 编码器保存，推进逻辑全部在这里。
pub struct StrEncodeMachine<'a, 'v> {
    state_: &'a mut StrEncodeState<'v>,
}

impl TrEncodeMachine for StrEncodeMachine<'_, '_> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let total_base = state.total_;
        let mut written = 0usize;
        loop {
            match state.stage_ {
                StrStage::Open => {
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = b'"';
                    written += 1;
                    state.stage_ = StrStage::Body;
                }
                StrStage::Body => {
                    while state.pos_ < state.value_.len() {
                        if written == tx.len() {
                            break;
                        }
                        let byte = state.value_[state.pos_];
                        if byte == b'"' || byte == b'\\' || byte < 0x20 {
                            return Err(JsonEncodeError::new_(
                                JsonEncodeKind::InvalidString,
                                written,
                                total_base + written,
                            ));
                        }
                        tx[written] = byte;
                        written += 1;
                        state.pos_ += 1;
                    }
                    if state.pos_ < state.value_.len() {
                        break;
                    }
                    state.stage_ = StrStage::Close;
                }
                StrStage::Close => {
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = b'"';
                    written += 1;
                    state.stage_ = StrStage::Done;
                }
                StrStage::Done => {
                    state.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: state.total_,
                    });
                }
            }
        }
        state.total_ += written;
        let needed = match state.stage_ {
            StrStage::Open => 1,
            StrStage::Body => (state.value_.len() - state.pos_) + 1,
            StrStage::Close => 1,
            StrStage::Done => 0,
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl<'v> TrEncoder<str> for StrEncoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a>
        = StrEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        StrEncodeMachine {
            state_: &mut self.state_,
        }
    }
}
