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

/// `str` MessagePack 编码的持久状态。
struct StrEncodeState<'v> {
    value_: &'v [u8],
    len_: u32,
    kind_: StrKind,
    header_pos_: u8,
    body_pos_: usize,
    error_: Option<MpEncodeKind>,
    total_: usize,
}

/// `str` 的 MessagePack 编码器。
///
/// 编码器只保存值引用与编码状态，不实现推进逻辑；推进由 [`StrEncodeMachine`]
/// 完成。
pub struct StrEncoder<'v> {
    state_: StrEncodeState<'v>,
}

impl<'v> StrEncoder<'v> {
    /// 构造一个字符串编码器。
    pub fn new(value: &'v str) -> Self {
        let value = value.as_bytes();
        let state = match checked_len_(value.len()) {
            Ok(len) => StrEncodeState {
                value_: value,
                len_: len,
                kind_: StrKind::of_(len),
                header_pos_: 0,
                body_pos_: 0,
                error_: None,
                total_: 0,
            },
            Err(kind) => StrEncodeState {
                value_: value,
                len_: 0,
                kind_: StrKind::Fix,
                header_pos_: 0,
                body_pos_: 0,
                error_: Some(kind),
                total_: 0,
            },
        };
        StrEncoder { state_: state }
    }
}

/// [`StrEncoder`] 的 sans-io 状态机。
pub struct StrEncodeMachine<'a, 'v> {
    state_: &'a mut StrEncodeState<'v>,
}

impl TrEncodeMachine for StrEncodeMachine<'_, '_> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        if let Some(kind) = state.error_ {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let mut written = 0usize;
        loop {
            if state.header_pos_ < state.kind_.header_len_() {
                if written == tx.len() {
                    break;
                }
                tx[written] = state.kind_.header_byte_(state.len_, state.header_pos_);
                written += 1;
                state.header_pos_ += 1;
                continue;
            }
            let remaining = state.value_.len() - state.body_pos_;
            if remaining == 0 {
                state.total_ += written;
                return Ok(EncodeMachineStatus::Success {
                    written,
                    sum: state.total_,
                });
            }
            if written == tx.len() {
                break;
            }
            let take = core::cmp::min(remaining, tx.len() - written);
            tx[written..written + take]
                .copy_from_slice(&state.value_[state.body_pos_..state.body_pos_ + take]);
            written += take;
            state.body_pos_ += take;
        }
        state.total_ += written;
        let needed = if state.header_pos_ < state.kind_.header_len_() {
            (state.kind_.header_len_() - state.header_pos_) as usize
        } else {
            state.value_.len() - state.body_pos_
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl<'v> TrEncoder<str> for StrEncoder<'v> {
    type Error = MpEncodeError;
    type Machine<'a>
        = StrEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        StrEncodeMachine {
            state_: &mut self.state_,
        }
    }
}
