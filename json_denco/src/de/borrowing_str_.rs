use abs_denco::de::{DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder};

use crate::error_::{JsonDecodeError, JsonDecodeKind};

/// `str` 零拷贝 JSON 解码的持久状态。
struct BorrowingStrDecodeState<'buf> {
    value_: Option<&'buf str>,
    done_: bool,
}

/// `str` 的零拷贝 JSON 解码器。
///
/// 解码器只保存解码状态，不实现推进逻辑；推进由
/// [`BorrowingStrDecodeMachine`] 完成。要求整条字符串在一次 `feed` 的稳定切片
/// 里出现，这样输出可以直接借用输入。跨段字符串请用 owned 的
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
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let mut index = 0usize;
        if rx.first() != Some(&b'"') {
            return Err(JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, 0, 0));
        }
        index += 1;
        let start = index;
        loop {
            match rx.get(index) {
                None => {
                    return Err(JsonDecodeError::new_(
                        JsonDecodeKind::UnexpectedEof,
                        rx.len(),
                        rx.len(),
                    ));
                }
                Some(&b'"') => {
                    let text = core::str::from_utf8(&rx[start..index]).map_err(|_| {
                        JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, index, index)
                    })?;
                    state.value_ = Some(text);
                    state.done_ = true;
                    return Ok(DecodeMachineStatus::Success {
                        read: index + 1,
                        sum: index + 1,
                    });
                }
                Some(&b'\\') => {
                    return Err(JsonDecodeError::new_(
                        JsonDecodeKind::UnsupportedEscape,
                        index,
                        index,
                    ));
                }
                Some(&byte) if byte < 0x20 => {
                    return Err(JsonDecodeError::new_(
                        JsonDecodeKind::InvalidSyntax,
                        index,
                        index,
                    ));
                }
                Some(_) => index += 1,
            }
        }
    }
}

impl<'buf> TrBorrowingDecoder<'buf, str> for BorrowingStrDecoder<'buf> {
    type Error = JsonDecodeError;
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
