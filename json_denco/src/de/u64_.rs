use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use crate::{
    error_::JsonDecodeError,
    format_::{DecodeFormat, NumScan},
};

/// `u64` 的 JSON 解码器。
///
/// 十进制数字 token 的扫描/溢出判定由 format-layer 负责；decoder 只持有 format
/// 状态与最终值。
///
/// 遇到第一个非数字字节就成功，并且**不消费**该字节；它是 `,`、`]` 还是非法
/// 分隔符由父解码器或调用方决定。
pub struct U64Decoder {
    format_: DecodeFormat,
}

impl U64Decoder {
    /// 构造一个空的 `u64` 解码器。
    pub fn new() -> Self {
        U64Decoder {
            format_: DecodeFormat::new_(),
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
    format_: &'a mut DecodeFormat,
}

impl TrDecodeMachine for U64DecodeMachine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        match self.format_.read_u64(rx, 0)? {
            NumScan::NeedMore { read, needed } => {
                Ok(DecodeMachineStatus::Progress { read, needed })
            }
            NumScan::Done { read, sum } => Ok(DecodeMachineStatus::Success { read, sum }),
        }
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
            format_: &mut self.format_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.format_.num_done_() {
            Ok(self.format_.num_value_())
        } else {
            Err(self)
        }
    }
}
