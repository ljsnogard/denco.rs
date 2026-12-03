use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use super::u64_::U64Decoder;
use crate::{
    error_::MpDecodeError,
    format_::{ArrayHeaderScan, DecodeFormat},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayStage {
    Header,
    Elements,
    Done,
}

/// `[u64]` MessagePack `array` 解码的持久状态。
struct VecU64DecodeState {
    stage_: ArrayStage,
    len_: u32,
    index_: usize,
    child_: Option<U64Decoder>,
    total_: usize,
}

/// `[u64]` 的 MessagePack `array` 解码器。
///
/// 解码器持有目标 `Vec<u64, A>` 与解码状态，不实现推进逻辑；推进由
/// [`VecU64DecodeMachine`] 完成。
pub struct VecU64Decoder<A: Allocator = Global> {
    values_: Vec<u64, A>,
    state_: VecU64DecodeState,
    format_: DecodeFormat,
}

impl VecU64Decoder {
    /// 用 `Global` 分配器构造一个空的 `array` 解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> VecU64Decoder<A> {
    /// 用指定分配器构造一个空的 `array` 解码器。
    pub fn new_in(alloc: A) -> Self {
        VecU64Decoder {
            values_: Vec::new_in(alloc),
            state_: VecU64DecodeState {
                stage_: ArrayStage::Header,
                len_: 0,
                index_: 0,
                child_: None,
                total_: 0,
            },
            format_: DecodeFormat::new_(),
        }
    }
}

impl<A: Allocator + Default> Default for VecU64Decoder<A> {
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

/// [`VecU64Decoder`] 的 sans-io 状态机。
pub struct VecU64DecodeMachine<'a, A: Allocator = Global> {
    values_: &'a mut Vec<u64, A>,
    state_: &'a mut VecU64DecodeState,
    format_: &'a mut DecodeFormat,
}

impl<A: Allocator> TrDecodeMachine for VecU64DecodeMachine<'_, A> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let values = &mut *self.values_;
        let state = &mut *self.state_;
        let format = &mut *self.format_;
        let total_base = state.total_;
        let mut read = 0usize;
        loop {
            match state.stage_ {
                ArrayStage::Header => {
                    match format.read_array_header(&rx[read..], total_base)? {
                        ArrayHeaderScan::NeedMore { read: r, needed } => {
                            read += r;
                            return Ok(DecodeMachineStatus::Progress { read, needed });
                        }
                        ArrayHeaderScan::Done { len, read: r, sum } => {
                            read += r;
                            state.total_ = sum;
                            state.len_ = len;
                            state.index_ = 0;
                            state.stage_ = if len == 0 {
                                ArrayStage::Done
                            } else {
                                ArrayStage::Elements
                            };
                            if len == 0 {
                                return Ok(DecodeMachineStatus::Success {
                                    read,
                                    sum: state.total_,
                                });
                            }
                            // 长度头在本段已消费；下一段从元素开始，避免把
                            // header 的 read 与元素偏移混在一起。
                            return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                        }
                    }
                }
                ArrayStage::Elements => {
                    if state.index_ >= state.len_ as usize {
                        state.stage_ = ArrayStage::Done;
                        state.total_ += read;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: state.total_,
                        });
                    }
                    if state.child_.is_none() {
                        state.child_ = Some(U64Decoder::new());
                    }
                    let outcome = match state.child_.as_mut() {
                        Some(child) => {
                            let mut machine = child.machine();
                            machine.feed(&rx[read..])
                        }
                        None => break,
                    };
                    match outcome {
                        Ok(DecodeMachineStatus::Progress { read: r, needed: _ }) => {
                            read += r;
                            state.total_ += read;
                            return Ok(DecodeMachineStatus::Progress { read, needed: 0 });
                        }
                        Ok(DecodeMachineStatus::Success { read: r, sum: _ }) => {
                            read += r;
                            let value = state
                                .child_
                                .take()
                                .and_then(|child| child.try_into_output().ok())
                                .unwrap_or(0);
                            values.push(value);
                            state.index_ += 1;
                        }
                        Err(err) => {
                            return Err(err.rebase_(read, total_base + read));
                        }
                    }
                }
                ArrayStage::Done => {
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

impl<A: Allocator> TrDecoder<[u64]> for VecU64Decoder<A> {
    type Error = MpDecodeError;
    type Machine<'a>
        = VecU64DecodeMachine<'a, A>
    where
        Self: 'a;
    type Output = Vec<u64, A>;

    fn machine(&mut self) -> Self::Machine<'_> {
        VecU64DecodeMachine {
            values_: &mut self.values_,
            state_: &mut self.state_,
            format_: &mut self.format_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.stage_ == ArrayStage::Done {
            Ok(self.values_)
        } else {
            Err(self)
        }
    }
}
