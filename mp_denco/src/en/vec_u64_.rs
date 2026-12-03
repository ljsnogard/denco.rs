use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use super::{
    len_::{be_byte_, checked_len_},
    u64_::U64Encoder,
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

/// `[u64]` 的 MessagePack `array` 编码器。
pub struct VecU64Encoder<'v> {
    values_: &'v [u64],
    len_: u32,
    kind_: ArrayKind,
    header_pos_: u8,
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64Encoder>,
    error_: Option<MpEncodeKind>,
    total_: usize,
}

impl<'v> VecU64Encoder<'v> {
    /// 构造一个 `array` 编码器。
    pub fn new(value: &'v [u64]) -> Self {
        match checked_len_(value.len()) {
            Ok(len) => VecU64Encoder {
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
            Err(kind) => VecU64Encoder {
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
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        if let Some(kind) = self.error_ {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let mut written = 0usize;
        loop {
            if self.stage_ == ArrayStage::Header {
                if self.header_pos_ < self.kind_.header_len_() {
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = self.kind_.header_byte_(self.len_, self.header_pos_);
                    written += 1;
                    self.header_pos_ += 1;
                }
                if self.header_pos_ == self.kind_.header_len_() {
                    self.stage_ = if self.len_ == 0 {
                        ArrayStage::Done
                    } else {
                        ArrayStage::Element
                    };
                }
                continue;
            }
            match self.stage_ {
                ArrayStage::Header => continue,
                ArrayStage::Element => {
                    if self.index_ >= self.len_ as usize {
                        self.stage_ = ArrayStage::Done;
                        continue;
                    }
                    if self.child_.is_none() {
                        self.child_ = Some(U64Encoder::new(self.values_[self.index_]));
                    }
                    let outcome = match self.child_.as_mut() {
                        Some(child) => child.feed_(&mut tx[written..]),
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
                            self.index_ += 1;
                            self.child_ = None;
                        }
                        Err(err) => {
                            return Err(err.rebase_(written, self.total_ + written));
                        }
                    }
                }
                ArrayStage::Done => {
                    self.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: self.total_,
                    });
                }
            }
        }
        self.total_ += written;
        Ok(EncodeMachineStatus::Progress { written, needed: 1 })
    }
}

/// [`VecU64Encoder`] 的 sans-io 状态机。
pub struct VecU64EncodeMachine<'a, 'v> {
    encoder_: &'a mut VecU64Encoder<'v>,
}

impl TrEncodeMachine for VecU64EncodeMachine<'_, '_> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        self.encoder_.feed_(tx)
    }
}

impl<'v> TrEncoder<[u64]> for VecU64Encoder<'v> {
    type Error = MpEncodeError;
    type Machine<'a>
        = VecU64EncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        VecU64EncodeMachine { encoder_: self }
    }
}
