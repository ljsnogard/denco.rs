use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::error_::{JsonEncodeError, JsonEncodeErrKind};

const POW10: [u64; 20] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
    100_000_000_000,
    1_000_000_000_000,
    10_000_000_000_000,
    100_000_000_000_000,
    1_000_000_000_000_000,
    10_000_000_000_000_000,
    100_000_000_000_000_000,
    1_000_000_000_000_000_000,
    10_000_000_000_000_000_000,
];

fn digits_len_(value: u64) -> u8 {
    let mut len = 1u8;
    let mut rest = value;
    while rest >= 10 {
        rest /= 10;
        len += 1;
    }
    len
}

/// `u64` 的 JSON 编码器。
pub struct U64Encoder {
    machine_: U64EncodeMachine,
}

impl U64Encoder {
    /// 构造一个 `u64` 编码器。
    pub fn new(value: u64) -> Self {
        U64Encoder {
            machine_: U64EncodeMachine::new_(value),
        }
    }
}

/// [`JsonU64Encoder`] 持有的编码状态。
///
/// 不保存数字字节；`feed` 按位从 `value_` 计算出下一个十进制数字。
pub struct U64EncodeMachine {
    value_: u64,
    len_: u8,
    pos_: u8,
}

impl U64EncodeMachine {
    fn new_(value: u64) -> Self {
        U64EncodeMachine {
            value_: value,
            len_: digits_len_(value),
            pos_: 0,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, JsonEncodeError> {
        let mut written = 0usize;
        while (self.pos_ as usize) < (self.len_ as usize) && written < tx.len() {
            let exponent = self.len_ - 1 - self.pos_;
            let digit = (self.value_ / POW10[exponent as usize]) % 10;
            tx[written] = b'0' + digit as u8;
            written += 1;
            self.pos_ += 1;
        }
        if self.pos_ == self.len_ {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: self.pos_ as usize,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: (self.len_ - self.pos_) as usize,
            })
        }
    }
}

impl TrEncodeMachine for &mut U64EncodeMachine {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        (*self).feed_(tx)
    }
}

impl TrEncoder<u64> for U64Encoder {
    type Error = JsonEncodeError;
    type Machine<'a> = &'a mut U64EncodeMachine where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.machine_
    }
}
