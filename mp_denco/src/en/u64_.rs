use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::{
    error_::MpEncodeError,
    tag_::{
        BITS_PER_BYTE, FIXINT_MAX, TAG_LEN, TAG_UINT8, TAG_UINT16, TAG_UINT32, TAG_UINT64, WIDTH_0,
        WIDTH_1, WIDTH_2, WIDTH_4, WIDTH_8,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum U64Form {
    Fix,
    U8,
    U16,
    U32,
    U64,
}

impl U64Form {
    fn of_(value: u64) -> (Self, u8) {
        if value <= FIXINT_MAX as u64 {
            (Self::Fix, WIDTH_0)
        } else if value <= u8::MAX as u64 {
            (Self::U8, WIDTH_1)
        } else if value <= u16::MAX as u64 {
            (Self::U16, WIDTH_2)
        } else if value <= u32::MAX as u64 {
            (Self::U32, WIDTH_4)
        } else {
            (Self::U64, WIDTH_8)
        }
    }

    fn tag_(self) -> u8 {
        match self {
            Self::Fix => 0,
            Self::U8 => TAG_UINT8,
            Self::U16 => TAG_UINT16,
            Self::U32 => TAG_UINT32,
            Self::U64 => TAG_UINT64,
        }
    }
}

/// `u64` MessagePack 编码的持久状态。
pub(crate) struct U64EncodeState {
    value_: u64,
    form_: U64Form,
    width_: u8,
    written_: u8,
}

impl U64EncodeState {
    pub(crate) fn new_(value: u64) -> Self {
        let (form, width) = U64Form::of_(value);
        U64EncodeState {
            value_: value,
            form_: form,
            width_: width,
            written_: 0,
        }
    }
}

/// `u64` 的 MessagePack 编码器。
///
/// 编码器只保存数值与编码状态，不实现推进逻辑；推进由 [`U64EncodeMachine`]
/// 完成。
pub struct U64Encoder {
    state_: U64EncodeState,
}

impl U64Encoder {
    /// 构造一个 `u64` 编码器。
    pub fn new(value: u64) -> Self {
        U64Encoder {
            state_: U64EncodeState::new_(value),
        }
    }
}

/// [`U64Encoder`] 的 sans-io 状态机。
pub struct U64EncodeMachine<'a> {
    pub(crate) state_: &'a mut U64EncodeState,
}

impl TrEncodeMachine for U64EncodeMachine<'_> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let total = TAG_LEN as usize + state.width_ as usize;
        let mut written = 0usize;
        if state.written_ == 0 {
            if tx.is_empty() {
                return Ok(EncodeMachineStatus::Progress {
                    written: 0,
                    needed: total,
                });
            }
            tx[0] = if state.form_ == U64Form::Fix {
                state.value_ as u8
            } else {
                state.form_.tag_()
            };
            written = TAG_LEN as usize;
            state.written_ = TAG_LEN;
        }
        while (state.written_ as usize) < total && written < tx.len() {
            let payload_pos = state.written_ as usize - TAG_LEN as usize;
            let shift = BITS_PER_BYTE * (state.width_ as u32 - 1 - payload_pos as u32);
            tx[written] = (state.value_ >> shift) as u8;
            written += 1;
            state.written_ += 1;
        }
        if state.written_ as usize == total {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: total,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: total - state.written_ as usize,
            })
        }
    }
}

impl TrEncoder<u64> for U64Encoder {
    type Error = MpEncodeError;
    type Machine<'a>
        = U64EncodeMachine<'a>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        U64EncodeMachine {
            state_: &mut self.state_,
        }
    }
}
