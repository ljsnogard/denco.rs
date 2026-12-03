use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use crate::error_::{JsonDecodeError, JsonDecodeKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum U64Stage {
    /// 还没有读到任何数字。
    Start,
    /// 正在累积十进制数字。
    Digits,
    /// 已经成功读到数字末尾（未消费分隔符）。
    Done,
}

/// `u64` JSON 解码的持久状态。
pub(crate) struct U64DecodeState {
    value_: u64,
    stage_: U64Stage,
    total_: usize,
}

impl U64DecodeState {
    pub(crate) fn new_() -> Self {
        U64DecodeState {
            value_: 0,
            stage_: U64Stage::Start,
            total_: 0,
        }
    }

    pub(crate) fn value_(&self) -> u64 {
        self.value_
    }

    fn done_(&self) -> bool {
        self.stage_ == U64Stage::Done
    }
}

/// `u64` 的 JSON 解码器。
///
/// 解码器只保存解码状态与最终值，不实现推进逻辑；推进由 [`U64DecodeMachine`]
/// 完成。遇到第一个非数字字节就成功，并且**不消费**该字节；它是 `,`、`]` 还是
/// 非法分隔符由父解码器或调用方决定。
pub struct U64Decoder {
    state_: U64DecodeState,
}

impl U64Decoder {
    /// 构造一个空的 `u64` 解码器。
    pub fn new() -> Self {
        U64Decoder {
            state_: U64DecodeState::new_(),
        }
    }
}

impl Default for U64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`U64Decoder`] 的 sans-io 状态机。
pub struct U64DecodeMachine<'a> {
    pub(crate) state_: &'a mut U64DecodeState,
}

impl TrDecodeMachine for U64DecodeMachine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let total_base = state.total_;
        let mut read = 0usize;
        loop {
            match state.stage_ {
                U64Stage::Start => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        state.stage_ = U64Stage::Digits;
                    }
                    Some(_) => {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            read,
                            total_base + read,
                        ));
                    }
                    None => break,
                },
                U64Stage::Digits => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        let digit = (byte - b'0') as u64;
                        let Some(next) = state
                            .value_
                            .checked_mul(10)
                            .and_then(|current| current.checked_add(digit))
                        else {
                            return Err(JsonDecodeError::new_(
                                JsonDecodeKind::NumberOverflow,
                                read,
                                total_base + read,
                            ));
                        };
                        state.value_ = next;
                        read += 1;
                    }
                    Some(_) => {
                        state.total_ += read;
                        state.stage_ = U64Stage::Done;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: state.total_,
                        });
                    }
                    None => break,
                },
                U64Stage::Done => {
                    state.total_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: state.total_,
                    });
                }
            }
        }
        state.total_ += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 1 })
    }
}

impl TrDecoder<u64> for U64Decoder {
    type Error = JsonDecodeError;
    type Machine<'a>
        = U64DecodeMachine<'a>
    where
        Self: 'a;
    type Output = u64;

    fn machine(&mut self) -> Self::Machine<'_> {
        U64DecodeMachine {
            state_: &mut self.state_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.done_() {
            Ok(self.state_.value_())
        } else {
            Err(self)
        }
    }
}
