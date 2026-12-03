use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use super::len_::{be_byte_, checked_len_};
use crate::{
    error_::{MpEncodeError, MpEncodeKind},
    tag_::{
        FIXSTR_MAX_LEN, TAG_FIXSTR_MIN, TAG_LEN, TAG_STR8, TAG_STR16, TAG_STR32, WIDTH_1, WIDTH_2,
        WIDTH_4,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrKind {
    Fix,
    Str8,
    Str16,
    Str32,
}

impl StrKind {
    fn of_(len: u32) -> Self {
        if len <= FIXSTR_MAX_LEN {
            Self::Fix
        } else if len <= u8::MAX as u32 {
            Self::Str8
        } else if len <= u16::MAX as u32 {
            Self::Str16
        } else {
            Self::Str32
        }
    }

    fn header_len_(self) -> u8 {
        match self {
            Self::Fix => TAG_LEN,
            Self::Str8 => TAG_LEN + WIDTH_1,
            Self::Str16 => TAG_LEN + WIDTH_2,
            Self::Str32 => TAG_LEN + WIDTH_4,
        }
    }

    fn header_byte_(self, len: u32, pos: u8) -> u8 {
        match self {
            Self::Fix => TAG_FIXSTR_MIN | len as u8,
            Self::Str8 => {
                if pos == 0 {
                    TAG_STR8
                } else {
                    be_byte_(len, 0)
                }
            }
            Self::Str16 => {
                if pos == 0 {
                    TAG_STR16
                } else {
                    be_byte_(len, 2 - pos)
                }
            }
            Self::Str32 => {
                if pos == 0 {
                    TAG_STR32
                } else {
                    be_byte_(len, 4 - pos)
                }
            }
        }
    }
}

/// `str` 的 MessagePack 编码器。
///
/// 不保存字符串字节；`feed` 直接把值切片写进输出缓冲，长度头按
/// fixstr / str8 / str16 / str32 选择。
pub struct StrEncoder<'v> {
    value_: &'v [u8],
    len_: u32,
    kind_: StrKind,
    header_pos_: u8,
    body_pos_: usize,
    error_: Option<MpEncodeKind>,
    total_: usize,
}

impl<'v> StrEncoder<'v> {
    /// 构造一个字符串编码器。
    pub fn new(value: &'v str) -> Self {
        let value = value.as_bytes();
        match checked_len_(value.len()) {
            Ok(len) => StrEncoder {
                value_: value,
                len_: len,
                kind_: StrKind::of_(len),
                header_pos_: 0,
                body_pos_: 0,
                error_: None,
                total_: 0,
            },
            Err(kind) => StrEncoder {
                value_: value,
                len_: 0,
                kind_: StrKind::Fix,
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

/// [`StrEncoder`] 的 sans-io 状态机。
pub struct StrEncodeMachine<'a, 'v> {
    encoder_: &'a mut StrEncoder<'v>,
}

impl TrEncodeMachine for StrEncodeMachine<'_, '_> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        self.encoder_.feed_(tx)
    }
}

impl<'v> TrEncoder<str> for StrEncoder<'v> {
    type Error = MpEncodeError;
    type Machine<'a>
        = StrEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        StrEncodeMachine { encoder_: self }
    }
}
