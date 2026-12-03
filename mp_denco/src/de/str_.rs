use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};
use abs_str::String;

use super::len_::{LenBytes, invalid_tag_};
use crate::{
    error_::{MpDecodeError, MpDecodeKind},
    tag_::{
        BITS_PER_BYTE, FIXSTR_LEN_MASK, TAG_FIXSTR_MAX, TAG_FIXSTR_MIN, TAG_LEN, TAG_STR8,
        TAG_STR16, TAG_STR32,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Body,
    Done,
}

/// `str` MessagePack 解码的持久状态。
struct StrDecodeState {
    stage_: StrStage,
    len_: u32,
    remaining_: usize,
    total_: usize,
    string_start_: usize,
}

impl StrDecodeState {
    fn new_() -> Self {
        StrDecodeState {
            stage_: StrStage::Tag,
            len_: 0,
            remaining_: 0,
            total_: 0,
            string_start_: 0,
        }
    }

    fn done_(&self) -> bool {
        self.stage_ == StrStage::Done
    }
}

fn finish_body_<A: Allocator>(
    bytes: &mut Option<Vec<u8, A>>,
    value: &mut Option<String<A>>,
    state: &mut StrDecodeState,
    read: usize,
) -> Result<DecodeMachineStatus, MpDecodeError> {
    let total = state.total_ + read;
    let Some(bytes) = bytes.take() else {
        return Err(MpDecodeError::new_(MpDecodeKind::InvalidUtf8, read, total));
    };
    match String::from_utf8_in(bytes) {
        Ok(text) => {
            *value = Some(text);
            state.stage_ = StrStage::Done;
            state.total_ = total;
            Ok(DecodeMachineStatus::Success { read, sum: total })
        }
        Err(err) => {
            let invalid_abs = state.string_start_ + err.valid_up_to();
            let read_err = invalid_abs.saturating_sub(state.total_);
            Err(MpDecodeError::new_(
                MpDecodeKind::InvalidUtf8,
                read_err,
                invalid_abs,
            ))
        }
    }
}

/// `str` 的 owned MessagePack 解码器。
///
/// 解码器持有字节缓冲、最终字符串与解码状态，不实现推进逻辑；推进由
/// [`StrDecodeMachine`] 完成。分配器默认是 `Global`。
pub struct StrDecoder<A: Allocator = Global> {
    bytes_: Option<Vec<u8, A>>,
    value_: Option<String<A>>,
    state_: StrDecodeState,
}

impl StrDecoder {
    /// 用 `Global` 分配器构造一个空的字符串解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> StrDecoder<A> {
    /// 用指定分配器构造一个空的字符串解码器。
    pub fn new_in(alloc: A) -> Self {
        StrDecoder {
            bytes_: Some(Vec::new_in(alloc)),
            value_: None,
            state_: StrDecodeState::new_(),
        }
    }
}

impl<A: Allocator + Default> Default for StrDecoder<A> {
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

/// [`StrDecoder`] 的 sans-io 状态机。
pub struct StrDecodeMachine<'a, A: Allocator = Global> {
    bytes_: &'a mut Option<Vec<u8, A>>,
    value_: &'a mut Option<String<A>>,
    state_: &'a mut StrDecodeState,
}

impl<A: Allocator> TrDecodeMachine for StrDecodeMachine<'_, A> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let bytes = &mut *self.bytes_;
        let value = &mut *self.value_;
        let state = &mut *self.state_;
        let total_base = state.total_;
        let mut read = 0usize;
        loop {
            match state.stage_ {
                StrStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_FIXSTR_MIN..=TAG_FIXSTR_MAX => {
                            state.len_ = (tag & FIXSTR_LEN_MASK) as u32;
                            state.remaining_ = state.len_ as usize;
                            state.string_start_ = total_base + read;
                            state.stage_ = StrStage::Body;
                            if state.remaining_ == 0 {
                                return finish_body_(bytes, value, state, read);
                            }
                        }
                        TAG_STR8 => {
                            state.stage_ = StrStage::Header {
                                kind_: LenBytes::One,
                                pos_: 0,
                            };
                        }
                        TAG_STR16 => {
                            state.stage_ = StrStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_STR32 => {
                            state.stage_ = StrStage::Header {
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
                StrStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        state.len_ = (state.len_ << BITS_PER_BYTE) | byte as u32;
                        read += 1;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        state.remaining_ = state.len_ as usize;
                        state.string_start_ = total_base + read;
                        state.stage_ = StrStage::Body;
                        if state.remaining_ == 0 {
                            return finish_body_(bytes, value, state, read);
                        }
                    } else {
                        state.stage_ = StrStage::Header { kind_, pos_: pos };
                        state.total_ += read;
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    }
                }
                StrStage::Body => {
                    let take = core::cmp::min(state.remaining_, rx.len() - read);
                    if let Some(buf) = bytes.as_mut() {
                        buf.extend_from_slice(&rx[read..read + take]);
                    }
                    state.remaining_ -= take;
                    read += take;
                    if state.remaining_ == 0 {
                        return finish_body_(bytes, value, state, read);
                    }
                    state.total_ += read;
                    return Ok(DecodeMachineStatus::Progress {
                        read,
                        needed: state.remaining_,
                    });
                }
                StrStage::Done => {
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

impl<A: Allocator> TrDecoder<str> for StrDecoder<A> {
    type Error = MpDecodeError;
    type Machine<'a>
        = StrDecodeMachine<'a, A>
    where
        Self: 'a;
    type Output = String<A>;

    fn machine(&mut self) -> Self::Machine<'_> {
        StrDecodeMachine {
            bytes_: &mut self.bytes_,
            value_: &mut self.value_,
            state_: &mut self.state_,
        }
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.state_.done_() {
            self.value_.take().ok_or(self)
        } else {
            Err(self)
        }
    }
}
