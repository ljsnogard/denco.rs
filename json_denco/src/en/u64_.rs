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

/// `u64` JSON 编码的持久状态。
pub(crate) struct U64EncodeState {
    value_: u64,
    len_: u8,
    pos_: u8,
}

impl U64EncodeState {
    pub(crate) fn new_(value: u64) -> Self {
        U64EncodeState {
            value_: value,
            len_: digits_len_(value),
            pos_: 0,
        }
    }
}

/// `u64` 的 JSON 编码器。
///
/// 编码器只保存输入值与编码状态，不实现推进逻辑；推进由
/// [`U64EncodeMachine`] 完成。多个面向 `u64` 的编码器可以共用同一个状态机。
pub struct U64Encoder {
    state_: U64EncodeState,
}

impl U64Encoder {
    /// 构造一个 `u64` 编码器。
    pub fn new(value: u64) -> Self {
        U64Encoder {
            state_: U64EncodeState::new_(value),
        }
    }
}

/// [`U64Encoder`] 的 sans-io 状态机。
///
/// 状态机借用编码器持有的 `U64EncodeState`，在这里完成所有字节推进；编码器
/// 本身不再包含 `feed` 逻辑。
pub struct U64EncodeMachine<'a> {
    pub(crate) state_: &'a mut U64EncodeState,
}

impl TrEncodeMachine for U64EncodeMachine<'_> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let mut written = 0usize;
        while (state.pos_ as usize) < (state.len_ as usize) && written < tx.len() {
            let exponent = state.len_ - 1 - state.pos_;
            let digit = (state.value_ / POW10[exponent as usize]) % 10;
            tx[written] = b'0' + digit as u8;
            written += 1;
            state.pos_ += 1;
        }
        if state.pos_ == state.len_ {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: state.pos_ as usize,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: (state.len_ - state.pos_) as usize,
            })
        }
    }
}

impl TrEncoder<u64> for U64Encoder {
    type Error = JsonEncodeError;
    type Machine<'a>
        = U64EncodeMachine<'a>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        U64EncodeMachine {
            state_: &mut self.state_,
        }
    }
}
