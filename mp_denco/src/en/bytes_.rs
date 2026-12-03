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

/// `[u8]` MessagePack `bin` 编码的持久状态。
struct BytesEncodeState<'v> {
    value_: &'v [u8],
    len_: u32,
    kind_: BinKind,
    header_pos_: u8,
    body_pos_: usize,
    error_: Option<MpEncodeKind>,
    total_: usize,
}

/// `[u8]` 的 MessagePack `bin` 编码器。
///
/// 编码器只保存值引用与编码状态，不实现推进逻辑；推进由
/// [`BytesEncodeMachine`] 完成。
pub struct BytesEncoder<'v> {
    state_: BytesEncodeState<'v>,
}

impl<'v> BytesEncoder<'v> {
    /// 构造一个 `bin` 编码器。
    pub fn new(value: &'v [u8]) -> Self {
        let state = match checked_len_(value.len()) {
            Ok(len) => BytesEncodeState {
                value_: value,
                len_: len,
                kind_: BinKind::of_(len),
                header_pos_: 0,
                body_pos_: 0,
                error_: None,
                total_: 0,
            },
            Err(kind) => BytesEncodeState {
                value_: value,
                len_: 0,
                kind_: BinKind::Bin8,
                header_pos_: 0,
                body_pos_: 0,
                error_: Some(kind),
                total_: 0,
            },
        };
        BytesEncoder { state_: state }
    }
}

/// [`BytesEncoder`] 的 sans-io 状态机。
pub struct BytesEncodeMachine<'a, 'v> {
    state_: &'a mut BytesEncodeState<'v>,
}

impl TrEncodeMachine for BytesEncodeMachine<'_, '_> {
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

impl<'v> TrEncoder<[u8]> for BytesEncoder<'v> {
    type Error = MpEncodeError;
    type Machine<'a>
        = BytesEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        BytesEncodeMachine {
            state_: &mut self.state_,
        }
    }
}
