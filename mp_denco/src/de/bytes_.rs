use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use crate::{
    error_::MpDecodeError,
    format_::{DecodeFormat, StrScan},
};

/// `[u8]` 的 MessagePack `bin` 解码器。
///
/// 解码器只持有目标 `Vec<u8, A>` 与 format 状态；长度头/body 扫描由
/// format-layer 负责，推进由 [`BytesDecodeMachine`] 完成。
pub struct BytesDecoder<A: Allocator = Global> {
    bytes_: Vec<u8, A>,
    format_: DecodeFormat,
}

impl BytesDecoder {
    /// 用 `Global` 分配器构造一个空的 `bin` 解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> BytesDecoder<A> {
    /// 用指定分配器构造一个空的 `bin` 解码器。
    pub fn new_in(alloc: A) -> Self {
        BytesDecoder {
            bytes_: Vec::new_in(alloc),
            format_: DecodeFormat::new_(),
        }
    }
}

impl<A: Allocator + Default> Default for BytesDecoder<A> {
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

/// [`BytesDecoder`] 的 sans-io 状态机。
pub struct BytesDecodeMachine<'a, A: Allocator = Global> {
    bytes_: &'a mut Vec<u8, A>,
    format_: &'a mut DecodeFormat,
}

impl<A: Allocator> TrDecodeMachine for BytesDecodeMachine<'_, A> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        match self.format_.read_bin_into(rx, self.bytes_, 0)? {
            StrScan::NeedMore { read, needed } => {
                Ok(DecodeMachineStatus::Progress { read, needed })
            }
            StrScan::Done { read, sum } => Ok(DecodeMachineStatus::Success { read, sum }),
        }
    }
}

impl<A: Allocator> TrDecoder<[u8]> for BytesDecoder<A> {
    type Error = MpDecodeError;
    type Machine<'a>
        = BytesDecodeMachine<'a, A>
    where
        Self: 'a;
    type Output = Vec<u8, A>;

    fn machine(&mut self) -> Self::Machine<'_> {
        BytesDecodeMachine {
            bytes_: &mut self.bytes_,
            format_: &mut self.format_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.format_.bin_done_() {
            Ok(self.bytes_)
        } else {
            Err(self)
        }
    }
}
