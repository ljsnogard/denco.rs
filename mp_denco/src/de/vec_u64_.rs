use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use super::{
    len_::{LenBytes, invalid_tag_},
    u64_::{U64DecodeMachine, U64DecodeState},
};
use crate::{
    error_::MpDecodeError,
    tag_::{
        BITS_PER_BYTE, FIXARRAY_LEN_MASK, TAG_ARRAY16, TAG_ARRAY32, TAG_FIXARRAY_MAX,
        TAG_FIXARRAY_MIN, TAG_LEN,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Elements,
    Done,
}

/// `[u64]` MessagePack `array` 解码的持久状态。
struct VecU64DecodeState {
    stage_: ArrayStage,
    len_: u32,
    index_: usize,
    child_: Option<U64DecodeState>,
    total_: usize,
}

/// `[u64]` 的 MessagePack `array` 解码器。
///
/// 解码器持有目标 `Vec<u64, A>` 与解码状态，不实现推进逻辑；推进由
/// [`VecU64DecodeMachine`] 完成。
pub struct VecU64Decoder<A: Allocator = Global> {
    values_: Vec<u64, A>,
    state_: VecU64DecodeState,
}

impl VecU64Decoder {
    /// 用 `Global` 分配器构造一个空的 `array` 解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> VecU64Decoder<A> {
    /// 用指定分配器构造一个空的 `array` 解码器。
    pub fn new_in(alloc: A) -> Self {
        VecU64Decoder {
            values_: Vec::new_in(alloc),
            state_: VecU64DecodeState {
                stage_: ArrayStage::Tag,
                len_: 0,
                index_: 0,
                child_: None,
                total_: 0,
            },
        }
    }
}

impl<A: Allocator + Default> Default for VecU64Decoder<A> {
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

/// [`VecU64Decoder`] 的 sans-io 状态机。
pub struct VecU64DecodeMachine<'a, A: Allocator = Global> {
    values_: &'a mut Vec<u64, A>,
    state_: &'a mut VecU64DecodeState,
}

impl<A: Allocator> TrDecodeMachine for VecU64DecodeMachine<'_, A> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let values = &mut *self.values_;
        let state = &mut *self.state_;
        let total_base = state.total_;
        let mut read = 0usize;
        loop {
            match state.stage_ {
                ArrayStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_FIXARRAY_MIN..=TAG_FIXARRAY_MAX => {
                            state.len_ = (tag & FIXARRAY_LEN_MASK) as u32;
                            state.index_ = 0;
                            state.stage_ = if state.len_ == 0 {
                                ArrayStage::Done
                            } else {
                                ArrayStage::Elements
                            };
                            if state.len_ == 0 {
                                state.total_ += read;
                                return Ok(DecodeMachineStatus::Success {
                                    read,
                                    sum: state.total_,
                                });
                            }
                        }
                        TAG_ARRAY16 => {
                            state.stage_ = ArrayStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_ARRAY32 => {
                            state.stage_ = ArrayStage::Header {
                                kind_: LenBytes::Four,
                                pos_: 0,
                            };
                        }
                        _ => {
                            let tag_pos = read - TAG_LEN as usize;
                            return Err(invalid_tag_(tag_pos, total_base + tag_pos));
                        }
                    }
                }
                ArrayStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        state.len_ = (state.len_ << BITS_PER_BYTE) | byte as u32;
                        read += 1;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        state.index_ = 0;
                        state.stage_ = if state.len_ == 0 {
                            ArrayStage::Done
                        } else {
                            ArrayStage::Elements
                        };
                        if state.len_ == 0 {
                            state.total_ += read;
                            return Ok(DecodeMachineStatus::Success {
                                read,
                                sum: state.total_,
                            });
                        }
                    } else {
                        state.stage_ = ArrayStage::Header { kind_, pos_: pos };
                        state.total_ += read;
                        let needed = if matches!(state.stage_, ArrayStage::Elements) {
                            0
                        } else {
                            1
                        };
                        return Ok(DecodeMachineStatus::Progress { read, needed });
                    }
                }
                ArrayStage::Elements => {
                    if state.index_ >= state.len_ as usize {
                        state.stage_ = ArrayStage::Done;
                        state.total_ += read;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: state.total_,
                        });
                    }
                    if state.child_.is_none() {
                        state.child_ = Some(U64DecodeState::new_());
                    }
                    let outcome = match state.child_.as_mut() {
                        Some(child) => {
                            let mut machine = U64DecodeMachine { state_: child };
                            machine.feed(&rx[read..])
                        }
                        None => break,
                    };
                    match outcome {
                        Ok(DecodeMachineStatus::Progress { read: r, needed: _ }) => {
                            read += r;
                            state.total_ += read;
                            let needed = if matches!(state.stage_, ArrayStage::Elements) {
                                0
                            } else {
                                1
                            };
                            return Ok(DecodeMachineStatus::Progress { read, needed });
                        }
                        Ok(DecodeMachineStatus::Success { read: r, sum: _ }) => {
                            read += r;
                            let value = match state.child_.take() {
                                Some(child) => child.value_(),
                                None => 0,
                            };
                            values.push(value);
                            state.index_ += 1;
                        }
                        Err(err) => {
                            return Err(err.rebase_(read, total_base + read));
                        }
                    }
                }
                ArrayStage::Done => {
                    state.total_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: state.total_,
                    });
                }
            }
        }
        state.total_ += read;
        let needed = if matches!(state.stage_, ArrayStage::Elements) {
            0
        } else {
            1
        };
        Ok(DecodeMachineStatus::Progress { read, needed })
    }
}

impl<A: Allocator> TrDecoder<[u64]> for VecU64Decoder<A> {
    type Error = MpDecodeError;
    type Machine<'a>
        = VecU64DecodeMachine<'a, A>
    where
        Self: 'a;
    type Output = Vec<u64, A>;

    fn machine(&mut self) -> Self::Machine<'_> {
        VecU64DecodeMachine {
            values_: &mut self.values_,
            state_: &mut self.state_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.stage_ == ArrayStage::Done {
            Ok(self.values_)
        } else {
            Err(self)
        }
    }
}
