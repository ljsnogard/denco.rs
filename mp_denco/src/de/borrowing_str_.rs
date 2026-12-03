use abs_denco::de::{DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder};

use super::len_::{invalid_tag_, read_u8_, read_u16_, read_u32_, take_};
use crate::{
    error_::{MpDecodeError, MpDecodeKind},
    tag_::{
        FIXSTR_LEN_MASK, TAG_FIXSTR_MAX, TAG_FIXSTR_MIN, TAG_LEN, TAG_STR8, TAG_STR16, TAG_STR32,
    },
};

/// `str` 零拷贝 MessagePack 解码的持久状态。
struct BorrowingStrDecodeState<'buf> {
    value_: Option<&'buf str>,
    done_: bool,
}

/// `str` 的零拷贝 MessagePack 解码器。
///
/// 解码器只保存解码状态，不实现推进逻辑；推进由
/// [`BorrowingStrDecodeMachine`] 完成。要求整条 `str` 在一次 `feed` 的稳定切片
/// 里出现，输出直接借用输入。跨段字符串请用 owned 的
/// [`StrDecoder`](super::StrDecoder)。
pub struct BorrowingStrDecoder<'buf> {
    state_: BorrowingStrDecodeState<'buf>,
}

impl<'buf> BorrowingStrDecoder<'buf> {
    /// 构造一个空的零拷贝字符串解码器。
    pub fn new() -> Self {
        BorrowingStrDecoder {
            state_: BorrowingStrDecodeState {
                value_: None,
                done_: false,
            },
        }
    }
}

impl Default for BorrowingStrDecoder<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// [`BorrowingStrDecoder`] 的 sans-io 状态机。
pub struct BorrowingStrDecodeMachine<'a, 'buf> {
    state_: &'a mut BorrowingStrDecodeState<'buf>,
}

impl<'buf> TrBorrowingDecodeMachine<'buf> for BorrowingStrDecodeMachine<'_, 'buf> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let tag = *rx
            .first()
            .ok_or_else(|| MpDecodeError::new_(MpDecodeKind::UnexpectedEof, 0, 0))?;
        let (len, content_start) = match tag {
            TAG_FIXSTR_MIN..=TAG_FIXSTR_MAX => ((tag & FIXSTR_LEN_MASK) as usize, TAG_LEN as usize),
            TAG_STR8 => {
                let (next, len) = read_u8_(rx, 1)?;
                (len as usize, next)
            }
            TAG_STR16 => {
                let (next, len) = read_u16_(rx, 1)?;
                (len as usize, next)
            }
            TAG_STR32 => {
                let (next, len) = read_u32_(rx, 1)?;
                (len as usize, next)
            }
            _ => return Err(invalid_tag_(0, 0)),
        };
        let end = take_(rx, content_start, len)?;
        let text = core::str::from_utf8(&rx[content_start..end]).map_err(|err| {
            let invalid_abs = content_start + err.valid_up_to();
            MpDecodeError::new_(MpDecodeKind::InvalidUtf8, invalid_abs, invalid_abs)
        })?;
        state.value_ = Some(text);
        state.done_ = true;
        Ok(DecodeMachineStatus::Success {
            read: end,
            sum: end,
        })
    }
}

impl<'buf> TrBorrowingDecoder<'buf, str> for BorrowingStrDecoder<'buf> {
    type Error = MpDecodeError;
    type Machine<'a>
        = BorrowingStrDecodeMachine<'a, 'buf>
    where
        Self: 'a;
    type Output = &'buf str;

    fn machine(&mut self) -> Self::Machine<'_> {
        BorrowingStrDecodeMachine {
            state_: &mut self.state_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            self.state_.value_.ok_or(self)
        } else {
            Err(self)
        }
    }
}
