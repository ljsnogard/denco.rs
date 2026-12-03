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

/// `u64` 的 JSON 解码器。
///
/// 遇到第一个非数字字节就成功，并且**不消费**该字节；它是 `,`、`]` 还是非法
/// 分隔符由父解码器或调用方决定。因此顶层 `u64` 需要一个帧边界（例如空白或
/// 驱动提供的 EOF 约定）。
pub struct U64Decoder {
    value_: u64,
    stage_: U64Stage,
    total_: usize,
}

impl U64Decoder {
    /// 构造一个空的 `u64` 解码器。
    pub fn new() -> Self {
        U64Decoder {
            value_: 0,
            stage_: U64Stage::Start,
            total_: 0,
        }
    }

    pub(crate) fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
        let total_base = self.total_;
        let mut read = 0usize;
        loop {
            match self.stage_ {
                U64Stage::Start => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        self.stage_ = U64Stage::Digits;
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
                        let Some(next) = self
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
                        self.value_ = next;
                        read += 1;
                    }
                    Some(_) => {
                        self.total_ += read;
                        self.stage_ = U64Stage::Done;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.total_,
                        });
                    }
                    None => break,
                },
                U64Stage::Done => {
                    self.total_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.total_,
                    });
                }
            }
        }
        self.total_ += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 1 })
    }

    pub(crate) fn value_(&self) -> u64 {
        self.value_
    }

    fn done_(&self) -> bool {
        self.stage_ == U64Stage::Done
    }
}

impl Default for U64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`U64Decoder`] 的 sans-io 状态机。
pub struct U64DecodeMachine<'a> {
    decoder_: &'a mut U64Decoder,
}

impl TrDecodeMachine for U64DecodeMachine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        self.decoder_.feed_(rx)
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
        U64DecodeMachine { decoder_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_() {
            Ok(self.value_())
        } else {
            Err(self)
        }
    }
}
