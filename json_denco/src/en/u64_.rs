use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::error_::JsonEncodeError;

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
///
/// 不保存数字字节；每次 [`TrEncodeMachine::feed`] 按位从数值重新算出下一个
/// 十进制数字。因此编码器不需要任何分配器，`Global` / arena 与本类型无关。
pub struct U64Encoder {
    value_: u64,
    len_: u8,
    pos_: u8,
}

impl U64Encoder {
    /// 构造一个 `u64` 编码器。
    pub fn new(value: u64) -> Self {
        U64Encoder {
            value_: value,
            len_: digits_len_(value),
            pos_: 0,
        }
    }

    pub(crate) fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, JsonEncodeError> {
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

/// [`U64Encoder`] 的 sans-io 状态机。
///
/// 机器本身只持有编码器引用；数字长度、当前位等状态都在编码器里。
pub struct U64EncodeMachine<'a> {
    encoder_: &'a mut U64Encoder,
}

impl TrEncodeMachine for U64EncodeMachine<'_> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        self.encoder_.feed_(tx)
    }
}

impl TrEncoder<u64> for U64Encoder {
    type Error = JsonEncodeError;
    type Machine<'a>
        = U64EncodeMachine<'a>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        U64EncodeMachine { encoder_: self }
    }
}
