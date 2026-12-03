use abs_denco::de::{
    DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder, TrDecodeMachine,
    TrDecoder,
};

use crate::error_::{JsonDecodeError, JsonDecodeKind};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// u64
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `u64` 的 JSON 解码器。
pub struct U64Decoder {
    machine_: U64DecodeMachine,
}

impl U64Decoder {
    /// 构造一个空的 `u64` 解码器。
    pub fn new() -> Self {
        U64Decoder {
            machine_: U64DecodeMachine {
                value_: 0,
                consumed_: 0,
                done_: false,
            },
        }
    }
}

impl Default for U64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonU64Decoder`] 持有的解码状态。
pub struct U64DecodeMachine {
    value_: u64,
    consumed_: usize,
    done_: bool,
}

impl U64DecodeMachine {
    fn value_(&self) -> u64 {
        self.value_
    }

    fn feed_(
        &mut self,
        rx: &[u8],
    ) -> Result<DecodeMachineStatus, JsonDecodeError> {
        let mut read = 0usize;
        loop {
            match rx.get(read) {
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
                            self.consumed_ + read,
                        ));
                    };
                    self.value_ = next;
                    read += 1;
                }
                Some(_) => {
                    if self.consumed_ == 0 && read == 0 {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            0,
                            0,
                        ));
                    }
                    // 不消费这个字节；调用方决定它是不是合法分隔符。
                    self.consumed_ += read;
                    self.done_ = true;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.consumed_,
                    });
                }
                None => {
                    if self.consumed_ == 0 && read == 0 {
                        return Ok(DecodeMachineStatus::Progress { read: 0, needed: 1 });
                    }
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                }
            }
        }
    }
}

impl TrDecodeMachine for &mut U64DecodeMachine {
    type Error = JsonDecodeError;

    fn feed(
        &mut self,
        rx: &[u8],
    ) -> Result<DecodeMachineStatus, Self::Error> {
        U64DecodeMachine::feed_(self, rx)
    }
}

impl TrDecoder<u64> for U64Decoder {
    type Error = JsonDecodeError;
    type Machine<'a> = &'a mut U64DecodeMachine where Self: 'a;
    type Output = u64;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.machine_
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.machine_.done_ {
            Ok(self.machine_.value_())
        } else {
            Err(self)
        }
    }
}
