use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use super::len_::{LenBytes, invalid_tag_};
use crate::{
    error_::MpDecodeError,
    tag_::{BITS_PER_BYTE, TAG_BIN8, TAG_BIN16, TAG_BIN32, TAG_LEN},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Body,
    Done,
}

/// `[u8]` MessagePack `bin` 解码的持久状态。
struct BytesDecodeState {
    stage_: BinStage,
    len_: u32,
    remaining_: usize,
    total_: usize,
}

/// `[u8]` 的 MessagePack `bin` 解码器。
///
/// 解码器持有目标 `Vec<u8, A>` 与解码状态，不实现推进逻辑；推进由
/// [`BytesDecodeMachine`] 完成。分配器默认是 `Global`。
pub struct BytesDecoder<A: Allocator = Global> {
    bytes_: Vec<u8, A>,
    state_: BytesDecodeState,
}

impl BytesDecoder {
    /// 用 `Global` 分配器构造一个空的 `bin` 解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> BytesDecoder<A> {
    /// 用指定分配器构造一个空的 `bin` 解码器。
    pub fn new_in(alloc: A) -> Self {
        BytesDecoder {
            bytes_: Vec::new_in(alloc),
            state_: BytesDecodeState {
                stage_: BinStage::Tag,
                len_: 0,
                remaining_: 0,
                total_: 0,
            },
        }
    }
}

impl<A: Allocator + Default> Default for BytesDecoder<A> {
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

/// [`BytesDecoder`] 的 sans-io 状态机。
pub struct BytesDecodeMachine<'a, A: Allocator = Global> {
    bytes_: &'a mut Vec<u8, A>,
    state_: &'a mut BytesDecodeState,
}

impl<A: Allocator> TrDecodeMachine for BytesDecodeMachine<'_, A> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let bytes = &mut *self.bytes_;
        let state = &mut *self.state_;
        let total_base = state.total_;
        let mut read = 0usize;
        loop {
            match state.stage_ {
                BinStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_BIN8 => {
                            state.stage_ = BinStage::Header {
                                kind_: LenBytes::One,
                                pos_: 0,
                            };
                        }
                        TAG_BIN16 => {
                            state.stage_ = BinStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_BIN32 => {
                            state.stage_ = BinStage::Header {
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
                BinStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        state.len_ = (state.len_ << BITS_PER_BYTE) | byte as u32;
                        read += 1;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        state.remaining_ = state.len_ as usize;
                        state.stage_ = BinStage::Body;
                        if state.remaining_ == 0 {
                            state.stage_ = BinStage::Done;
                            state.total_ += read;
                            return Ok(DecodeMachineStatus::Success {
                                read,
                                sum: state.total_,
                            });
                        }
                    } else {
                        state.stage_ = BinStage::Header { kind_, pos_: pos };
                        state.total_ += read;
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    }
                }
                BinStage::Body => {
                    let take = core::cmp::min(state.remaining_, rx.len() - read);
                    bytes.extend_from_slice(&rx[read..read + take]);
                    state.remaining_ -= take;
                    read += take;
                    if state.remaining_ == 0 {
                        state.stage_ = BinStage::Done;
                        state.total_ += read;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: state.total_,
                        });
                    }
                    state.total_ += read;
                    return Ok(DecodeMachineStatus::Progress {
                        read,
                        needed: state.remaining_,
                    });
                }
                BinStage::Done => {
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

impl<A: Allocator> TrDecoder<[u8]> for BytesDecoder<A> {
    type Error = MpDecodeError;
    type Machine<'a>
        = BytesDecodeMachine<'a, A>
    where
        Self: 'a;
    type Output = Vec<u8, A>;

    fn machine(&mut self) -> Self::Machine<'_> {
        BytesDecodeMachine {
            bytes_: &mut self.bytes_,
            state_: &mut self.state_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.stage_ == BinStage::Done {
            Ok(self.bytes_)
        } else {
            Err(self)
        }
    }
}
