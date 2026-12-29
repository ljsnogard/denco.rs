use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::{error_::JsonEncodeError, format_::EncodeFormat};

/// `u64` 的 JSON 编码器。
///
/// 数值的十进制 token 由 format-layer 负责；编码器只持有 format 状态与累计
/// 写出量。
pub struct U64Encoder {
    format_: EncodeFormat,
    total_: usize,
}

impl U64Encoder {
    /// 构造一个 `u64` 编码器。
    pub fn new(value: u64) -> Self {
        let mut format = EncodeFormat::new_();
        format.begin_u64(value);
        U64Encoder {
            format_: format,
            total_: 0,
        }
    }
}

/// [`U64Encoder`] 的 sans-io 状态机。
pub struct U64EncodeMachine<'a> {
    format_: &'a mut EncodeFormat,
    total_: &'a mut usize,
}

impl TrEncodeMachine for U64EncodeMachine<'_> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let written = self.format_.write_u64(tx);
        *self.total_ += written;
        if self.format_.u64_done_() {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: *self.total_,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: self.format_.u64_needed_(),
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
            format_: &mut self.format_,
            total_: &mut self.total_,
        }
    }
}
