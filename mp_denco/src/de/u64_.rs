use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use crate::{
    error_::MpDecodeError,
    format_::{DecodeFormat, NumScan},
};

/// `u64` 的 MessagePack 解码器。
///
/// tag/payload 扫描由 format-layer 负责；decoder 只持 format 状态与最终值。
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

    /// 已完成解码时返回累计值；未完成时返回 `None`。
    ///
    /// 供消息层复用 `u64` 的 fixint/uint8/16/32/64 扫描逻辑：`u8`/`u16`/`u32`
    /// 目标在扫描完成后取原值并按目标类型做范围检查。
    pub(crate) fn value_(&self) -> Option<u64> {
        if self.format_.num_done_() {
            Some(self.format_.num_value_())
        } else {
            None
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
    type Error = MpDecodeError;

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
    type Error = MpDecodeError;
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
