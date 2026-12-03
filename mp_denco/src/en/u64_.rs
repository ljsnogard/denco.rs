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

/// `u64` 的 MessagePack 编码器。
///
/// 按值选择 positive fixint / uint8 / uint16 / uint32 / uint64；不保存 payload
/// 字节，`feed` 按 tag 宽度从数值右移取字节。
pub struct U64Encoder {
    value_: u64,
    form_: U64Form,
    width_: u8,
    written_: u8,
}

impl U64Encoder {
    /// 构造一个 `u64` 编码器。
    pub fn new(value: u64) -> Self {
        let (form, width) = U64Form::of_(value);
        U64Encoder {
            value_: value,
            form_: form,
            width_: width,
            written_: 0,
        }
    }

    pub(crate) fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        let total = TAG_LEN as usize + self.width_ as usize;
        let mut written = 0usize;
        if self.written_ == 0 {
            if tx.is_empty() {
                return Ok(EncodeMachineStatus::Progress {
                    written: 0,
                    needed: total,
                });
            }
            tx[0] = if self.form_ == U64Form::Fix {
                self.value_ as u8
            } else {
                self.form_.tag_()
            };
            written = TAG_LEN as usize;
            self.written_ = TAG_LEN;
        }
        while (self.written_ as usize) < total && written < tx.len() {
            let payload_pos = self.written_ as usize - TAG_LEN as usize;
            let shift = BITS_PER_BYTE * (self.width_ as u32 - 1 - payload_pos as u32);
            tx[written] = (self.value_ >> shift) as u8;
            written += 1;
            self.written_ += 1;
        }
        if self.written_ as usize == total {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: total,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: total - self.written_ as usize,
            })
        }
    }
}

/// [`U64Encoder`] 的 sans-io 状态机。
pub struct U64EncodeMachine<'a> {
    encoder_: &'a mut U64Encoder,
}

impl TrEncodeMachine for U64EncodeMachine<'_> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        self.encoder_.feed_(tx)
    }
}

impl TrEncoder<u64> for U64Encoder {
    type Error = MpEncodeError;
    type Machine<'a>
        = U64EncodeMachine<'a>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        U64EncodeMachine { encoder_: self }
    }
}
