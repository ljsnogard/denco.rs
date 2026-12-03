use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use super::{
    array_prefix_::ArrayStage,
    u64_::{U64DecodeMachine, U64DecodeState},
};
use crate::error_::{JsonDecodeError, JsonDecodeKind};

/// `[u64]` JSON 数组解码的持久状态。
struct VecU64DecodeState {
    stage_: ArrayStage,
    total_: usize,
    done_: bool,
    child_: Option<U64DecodeState>,
}

/// `[u64]` 的 JSON 数组解码器。
///
/// 解码器持有目标 `Vec<u64, A>` 与解码状态，不实现推进逻辑；推进由
/// [`VecU64DecodeMachine`] 完成。
pub struct VecU64Decoder<A: Allocator = Global> {
    values_: Vec<u64, A>,
    state_: VecU64DecodeState,
}

impl VecU64Decoder {
    /// 用 `Global` 分配器构造一个空的 `u64` 数组解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> VecU64Decoder<A> {
    /// 用指定分配器构造一个空的 `u64` 数组解码器。
    pub fn new_in(alloc: A) -> Self {
        VecU64Decoder {
            values_: Vec::new_in(alloc),
            state_: VecU64DecodeState {
                stage_: ArrayStage::Open,
                total_: 0,
                done_: false,
                child_: None,
            },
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
}

impl<A: Allocator> TrDecodeMachine for VecU64DecodeMachine<'_, A> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let values = &mut *self.values_;
        let state = &mut *self.state_;
        let total_base = state.total_;
        let mut read = 0usize;
        loop {
            match state.stage_ {
                ArrayStage::Open => match rx.get(read) {
                    Some(&b'[') => {
                        read += 1;
                        state.stage_ = ArrayStage::FirstOrEnd;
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
                ArrayStage::FirstOrEnd => match rx.get(read) {
                    Some(&b']') => {
                        read += 1;
                        state.stage_ = ArrayStage::Done;
                        state.total_ += read;
                        state.done_ = true;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: state.total_,
                        });
                    }
                    Some(_) => state.stage_ = ArrayStage::Element,
                    None => break,
                },
                ArrayStage::Element => {
                    if state.child_.is_none() {
                        state.child_ = Some(U64DecodeState::new_());
                    }
                    let outcome = match state.child_.as_mut() {
                        Some(child) => {
                            let mut machine = U64DecodeMachine { state_: child };
                            machine.feed(&rx[read..])
                        }
                        None => break,
                    };
                    match outcome {
                        Ok(DecodeMachineStatus::Progress { read: r, needed: _ }) => {
                            read += r;
                            state.total_ += read;
                            let needed = if matches!(state.stage_, ArrayStage::Element) {
                                0
                            } else {
                                1
                            };
                            return Ok(DecodeMachineStatus::Progress { read, needed });
                        }
                        Ok(DecodeMachineStatus::Success { read: r, sum: _ }) => {
                            read += r;
                            let value = match state.child_.take() {
                                Some(child) => child.value_(),
                                None => 0,
                            };
                            values.push(value);
                            state.stage_ = ArrayStage::CommaOrEnd;
                        }
                        Err(err) => {
                            return Err(err.rebase_(read, total_base + read));
                        }
                    }
                }
                ArrayStage::CommaOrEnd => match rx.get(read) {
                    Some(&b',') => {
                        read += 1;
                        state.stage_ = ArrayStage::Element;
                    }
                    Some(&b']') => {
                        read += 1;
                        state.stage_ = ArrayStage::Done;
                        state.total_ += read;
                        state.done_ = true;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: state.total_,
                        });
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
        let needed = if matches!(state.stage_, ArrayStage::Element) {
            0
        } else {
            1
        };
        Ok(DecodeMachineStatus::Progress { read, needed })
    }
}

impl<A: Allocator> TrDecoder<[u64]> for VecU64Decoder<A> {
    type Error = JsonDecodeError;
    type Machine<'a>
        = VecU64DecodeMachine<'a, A>
    where
        Self: 'a;
    type Output = Vec<u64, A>;

    fn machine(&mut self) -> Self::Machine<'_> {
        VecU64DecodeMachine {
            values_: &mut self.values_,
            state_: &mut self.state_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            Ok(self.values_)
        } else {
            Err(self)
        }
    }
}
