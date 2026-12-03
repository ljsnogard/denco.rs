use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use super::len_::{be_byte_, checked_len_};
use crate::{
    error_::{MpEncodeError, MpEncodeKind},
    tag_::{TAG_BIN8, TAG_BIN16, TAG_BIN32, TAG_LEN, WIDTH_1, WIDTH_2, WIDTH_4},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinKind {
    Bin8,
    Bin16,
    Bin32,
}

impl BinKind {
    fn of_(len: u32) -> Self {
        if len <= u8::MAX as u32 {
            Self::Bin8
        } else if len <= u16::MAX as u32 {
            Self::Bin16
        } else {
            Self::Bin32
        }
    }

    fn header_len_(self) -> u8 {
        match self {
            Self::Bin8 => TAG_LEN + WIDTH_1,
            Self::Bin16 => TAG_LEN + WIDTH_2,
            Self::Bin32 => TAG_LEN + WIDTH_4,
        }
    }

    fn header_byte_(self, len: u32, pos: u8) -> u8 {
        match self {
            Self::Bin8 => {
                if pos == 0 {
                    TAG_BIN8
                } else {
                    be_byte_(len, 0)
                }
            }
            Self::Bin16 => {
                if pos == 0 {
                    TAG_BIN16
                } else {
                    be_byte_(len, 2 - pos)
                }
            }
            Self::Bin32 => {
                if pos == 0 {
                    TAG_BIN32
                } else {
                    be_byte_(len, 4 - pos)
                }
            }
        }
    }
}

/// `[u8]` 的 MessagePack `bin` 编码器。
pub struct BytesEncoder<'v> {
    value_: &'v [u8],
    len_: u32,
    kind_: BinKind,
    header_pos_: u8,
    body_pos_: usize,
    error_: Option<MpEncodeKind>,
    total_: usize,
}

impl<'v> BytesEncoder<'v> {
    /// 构造一个 `bin` 编码器。
    pub fn new(value: &'v [u8]) -> Self {
        match checked_len_(value.len()) {
            Ok(len) => BytesEncoder {
                value_: value,
                len_: len,
                kind_: BinKind::of_(len),
                header_pos_: 0,
                body_pos_: 0,
                error_: None,
                total_: 0,
            },
            Err(kind) => BytesEncoder {
                value_: value,
                len_: 0,
                kind_: BinKind::Bin8,
                header_pos_: 0,
                body_pos_: 0,
                error_: Some(kind),
                total_: 0,
            },
        }
    }

    pub(crate) fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        if let Some(kind) = self.error_ {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let mut written = 0usize;
        loop {
            if self.header_pos_ < self.kind_.header_len_() {
                if written == tx.len() {
                    break;
                }
                tx[written] = self.kind_.header_byte_(self.len_, self.header_pos_);
                written += 1;
                self.header_pos_ += 1;
                continue;
            }
            let remaining = self.value_.len() - self.body_pos_;
            if remaining == 0 {
                self.total_ += written;
                return Ok(EncodeMachineStatus::Success {
                    written,
                    sum: self.total_,
                });
            }
            if written == tx.len() {
                break;
            }
            let take = core::cmp::min(remaining, tx.len() - written);
            tx[written..written + take]
                .copy_from_slice(&self.value_[self.body_pos_..self.body_pos_ + take]);
            written += take;
            self.body_pos_ += take;
        }
        self.total_ += written;
        Ok(EncodeMachineStatus::Progress { written, needed: 1 })
    }
}

/// [`BytesEncoder`] 的 sans-io 状态机。
pub struct BytesEncodeMachine<'a, 'v> {
    encoder_: &'a mut BytesEncoder<'v>,
}

impl TrEncodeMachine for BytesEncodeMachine<'_, '_> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        self.encoder_.feed_(tx)
    }
}

impl<'v> TrEncoder<[u8]> for BytesEncoder<'v> {
    type Error = MpEncodeError;
    type Machine<'a>
        = BytesEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        BytesEncodeMachine { encoder_: self }
    }
}
