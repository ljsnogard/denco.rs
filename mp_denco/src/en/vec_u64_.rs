use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use super::{
    len_::{be_byte_, checked_len_},
    u64_::{U64EncodeMachine, U64EncodeState},
};
use crate::{
    error_::{MpEncodeError, MpEncodeKind},
    tag_::{
        FIXARRAY_MAX_LEN, TAG_ARRAY16, TAG_ARRAY32, TAG_FIXARRAY_MIN, TAG_LEN, WIDTH_2, WIDTH_4,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayKind {
    Fix,
    Array16,
    Array32,
}

impl ArrayKind {
    fn of_(len: u32) -> Self {
        if len <= FIXARRAY_MAX_LEN {
            Self::Fix
        } else if len <= u16::MAX as u32 {
            Self::Array16
        } else {
            Self::Array32
        }
    }

    fn header_len_(self) -> u8 {
        match self {
            Self::Fix => TAG_LEN,
            Self::Array16 => TAG_LEN + WIDTH_2,
            Self::Array32 => TAG_LEN + WIDTH_4,
        }
    }

    fn header_byte_(self, len: u32, pos: u8) -> u8 {
        match self {
            Self::Fix => TAG_FIXARRAY_MIN | len as u8,
            Self::Array16 => {
                if pos == 0 {
                    TAG_ARRAY16
                } else {
                    be_byte_(len, 2 - pos)
                }
            }
            Self::Array32 => {
                if pos == 0 {
                    TAG_ARRAY32
                } else {
                    be_byte_(len, 4 - pos)
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayStage {
    Header,
    Element,
    Done,
}

/// `[u64]` MessagePack `array` 编码的持久状态。
struct VecU64EncodeState<'v> {
    values_: &'v [u64],
    len_: u32,
    kind_: ArrayKind,
    header_pos_: u8,
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64EncodeState>,
    error_: Option<MpEncodeKind>,
    total_: usize,
}

/// `[u64]` 的 MessagePack `array` 编码器。
///
/// 编码器只保存输入引用与编码状态，不实现推进逻辑；推进由
/// [`VecU64EncodeMachine`] 完成。
pub struct VecU64Encoder<'v> {
    state_: VecU64EncodeState<'v>,
}

impl<'v> VecU64Encoder<'v> {
    /// 构造一个 `array` 编码器。
    pub fn new(value: &'v [u64]) -> Self {
        let state = match checked_len_(value.len()) {
            Ok(len) => VecU64EncodeState {
                values_: value,
                len_: len,
                kind_: ArrayKind::of_(len),
                header_pos_: 0,
                index_: 0,
                stage_: ArrayStage::Header,
                child_: None,
                error_: None,
                total_: 0,
            },
            Err(kind) => VecU64EncodeState {
                values_: value,
                len_: 0,
                kind_: ArrayKind::Fix,
                header_pos_: 0,
                index_: 0,
                stage_: ArrayStage::Header,
                child_: None,
                error_: Some(kind),
                total_: 0,
            },
        };
        VecU64Encoder { state_: state }
    }
}

/// [`VecU64Encoder`] 的 sans-io 状态机。
pub struct VecU64EncodeMachine<'a, 'v> {
    state_: &'a mut VecU64EncodeState<'v>,
}

impl TrEncodeMachine for VecU64EncodeMachine<'_, '_> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        if let Some(kind) = state.error_ {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let mut written = 0usize;
        loop {
            if state.stage_ == ArrayStage::Header {
                if state.header_pos_ < state.kind_.header_len_() {
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = state.kind_.header_byte_(state.len_, state.header_pos_);
                    written += 1;
                    state.header_pos_ += 1;
                }
                if state.header_pos_ == state.kind_.header_len_() {
                    state.stage_ = if state.len_ == 0 {
                        ArrayStage::Done
                    } else {
                        ArrayStage::Element
                    };
                }
                continue;
            }
            match state.stage_ {
                ArrayStage::Header => continue,
                ArrayStage::Element => {
                    if state.index_ >= state.len_ as usize {
                        state.stage_ = ArrayStage::Done;
                        continue;
                    }
                    if state.child_.is_none() {
                        state.child_ = Some(U64EncodeState::new_(state.values_[state.index_]));
                    }
                    let outcome = match state.child_.as_mut() {
                        Some(child) => {
                            let mut machine = U64EncodeMachine { state_: child };
                            machine.feed(&mut tx[written..])
                        }
                        None => break,
                    };
                    match outcome {
                        Ok(EncodeMachineStatus::Progress {
                            written: w,
                            needed: _,
                        }) => {
                            written += w;
                            break;
                        }
                        Ok(EncodeMachineStatus::Success { written: w, sum: _ }) => {
                            written += w;
                            state.index_ += 1;
                            state.child_ = None;
                        }
                        Err(err) => {
                            return Err(err.rebase_(written, state.total_ + written));
                        }
                    }
                }
                ArrayStage::Done => {
                    state.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: state.total_,
                    });
                }
            }
        }
        state.total_ += written;
        let needed = if state.stage_ == ArrayStage::Header
            && state.header_pos_ < state.kind_.header_len_()
        {
            (state.kind_.header_len_() - state.header_pos_) as usize
        } else {
            // 元素正文长度由子 u64 编码器决定；使用 0 表示不确定。
            0
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl<'v> TrEncoder<[u64]> for VecU64Encoder<'v> {
    type Error = MpEncodeError;
    type Machine<'a>
        = VecU64EncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        VecU64EncodeMachine {
            state_: &mut self.state_,
        }
    }
}
