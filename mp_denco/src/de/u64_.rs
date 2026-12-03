use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use super::len_::invalid_tag_;
use crate::{
    error_::MpDecodeError,
    tag_::{
        BITS_PER_BYTE, FIXINT_MAX, TAG_LEN, TAG_UINT8, TAG_UINT16, TAG_UINT32, TAG_UINT64, WIDTH_1,
        WIDTH_2, WIDTH_4, WIDTH_8,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum U64Stage {
    Tag,
    Payload { width_: u8, pos_: u8 },
    Done,
}

/// `u64` MessagePack 解码的持久状态。
pub(crate) struct U64DecodeState {
    value_: u64,
    stage_: U64Stage,
    total_: usize,
}

impl U64DecodeState {
    pub(crate) fn new_() -> Self {
        U64DecodeState {
            value_: 0,
            stage_: U64Stage::Tag,
            total_: 0,
        }
    }

    pub(crate) fn value_(&self) -> u64 {
        self.value_
    }

    fn done_(&self) -> bool {
        self.stage_ == U64Stage::Done
    }
}

/// `u64` 的 MessagePack 解码器。
///
/// 解码器只保存解码状态与最终值，不实现推进逻辑；推进由 [`U64DecodeMachine`]
/// 完成。
pub struct U64Decoder {
    state_: U64DecodeState,
}

impl U64Decoder {
    /// 构造一个空的 `u64` 解码器。
    pub fn new() -> Self {
        U64Decoder {
            state_: U64DecodeState::new_(),
        }
    }
}

impl Default for U64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`U64Decoder`] 的 sans-io 状态机。
pub struct U64DecodeMachine<'a> {
    pub(crate) state_: &'a mut U64DecodeState,
}

impl TrDecodeMachine for U64DecodeMachine<'_> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let total_base = state.total_;
        let mut read = 0usize;
        loop {
            match state.stage_ {
                U64Stage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    match tag {
                        tag if tag <= FIXINT_MAX => {
                            state.value_ = tag as u64;
                            read += TAG_LEN as usize;
                            state.total_ += read;
                            state.stage_ = U64Stage::Done;
                            return Ok(DecodeMachineStatus::Success {
                                read,
                                sum: state.total_,
                            });
                        }
                        TAG_UINT8 => {
                            read += TAG_LEN as usize;
                            state.stage_ = U64Stage::Payload {
                                width_: WIDTH_1,
                                pos_: 0,
                            };
                        }
                        TAG_UINT16 => {
                            read += TAG_LEN as usize;
                            state.stage_ = U64Stage::Payload {
                                width_: WIDTH_2,
                                pos_: 0,
                            };
                        }
                        TAG_UINT32 => {
                            read += TAG_LEN as usize;
                            state.stage_ = U64Stage::Payload {
                                width_: WIDTH_4,
                                pos_: 0,
                            };
                        }
                        TAG_UINT64 => {
                            read += TAG_LEN as usize;
                            state.stage_ = U64Stage::Payload {
                                width_: WIDTH_8,
                                pos_: 0,
                            };
                        }
                        _ => {
                            return Err(invalid_tag_(read, total_base + read));
                        }
                    }
                }
                U64Stage::Payload { width_, pos_ } => {
                    let mut pos = pos_;
                    while pos < width_ {
                        let Some(&byte) = rx.get(read) else { break };
                        state.value_ = (state.value_ << BITS_PER_BYTE) | byte as u64;
                        pos += 1;
                        read += TAG_LEN as usize;
                    }
                    if pos == width_ {
                        state.total_ += read;
                        state.stage_ = U64Stage::Done;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: state.total_,
                        });
                    }
                    state.stage_ = U64Stage::Payload { width_, pos_: pos };
                    state.total_ += read;
                    return Ok(DecodeMachineStatus::Progress {
                        read,
                        needed: (width_ - pos) as usize,
                    });
                }
                U64Stage::Done => {
                    state.total_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: state.total_,
                    });
                }
            }
        }
        state.total_ += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 1 })
    }
}

impl TrDecoder<u64> for U64Decoder {
    type Error = MpDecodeError;
    type Machine<'a>
        = U64DecodeMachine<'a>
    where
        Self: 'a;
    type Output = u64;

    fn machine(&mut self) -> Self::Machine<'_> {
        U64DecodeMachine {
            state_: &mut self.state_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.done_() {
            Ok(self.state_.value_())
        } else {
            Err(self)
        }
    }
}
