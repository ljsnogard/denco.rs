use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use super::{array_prefix_::ArrayStage, u64_::U64Encoder};
use crate::{error_::JsonEncodeError, format_::EncodeFormat};

/// `[u64]` JSON 数组编码的持久状态。
struct VecU64EncodeState<'v> {
    values_: &'v [u64],
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64Encoder>,
    total_: usize,
}

/// `[u64]` 的 JSON 编码器。
///
/// 编码器只保存输入引用与状态；推进由 [`VecU64EncodeMachine`] 完成。
pub struct VecU64Encoder<'v> {
    state_: VecU64EncodeState<'v>,
    format_: EncodeFormat,
}

impl<'v> VecU64Encoder<'v> {
    /// 构造一个 `u64` 数组编码器。
    pub fn new(value: &'v [u64]) -> Self {
        VecU64Encoder {
            state_: VecU64EncodeState {
                values_: value,
                index_: 0,
                stage_: ArrayStage::Open,
                child_: None,
                total_: 0,
            },
            format_: EncodeFormat::new_(),
        }
    }
}

/// [`VecU64Encoder`] 的 sans-io 状态机。
pub struct VecU64EncodeMachine<'a, 'v> {
    state_: &'a mut VecU64EncodeState<'v>,
    format_: &'a mut EncodeFormat,
}

impl TrEncodeMachine for VecU64EncodeMachine<'_, '_> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let format = &mut *self.format_;
        let mut written = 0usize;
        loop {
            match state.stage_ {
                ArrayStage::Open => {
                    let w = format.write_array_open(&mut tx[written..]);
                    if w == 0 {
                        break;
                    }
                    written += w;
                    state.stage_ = if state.values_.is_empty() {
                        ArrayStage::Close
                    } else {
                        ArrayStage::Element
                    };
                }
                ArrayStage::Comma => {
                    let w = format.write_comma(&mut tx[written..]);
                    if w == 0 {
                        break;
                    }
                    written += w;
                    state.stage_ = ArrayStage::Element;
                }
                ArrayStage::Close => {
                    let w = format.write_array_close(&mut tx[written..]);
                    if w == 0 {
                        break;
                    }
                    written += w;
                    state.stage_ = ArrayStage::Done;
                }
                ArrayStage::Element => {
                    if state.child_.is_none() {
                        state.child_ = Some(U64Encoder::new(state.values_[state.index_]));
                    }
                    let outcome = match state.child_.as_mut() {
                        Some(child) => {
                            let mut machine = child.machine();
                            machine.feed(&mut tx[written..])
                        }
                        None => break,
                    };
                    match outcome {
                        Ok(EncodeMachineStatus::Progress {
                            written: w,
                            needed: _,
                        }) => {
                            written += w;
                            break;
                        }
                        Ok(EncodeMachineStatus::Success { written: w, sum: _ }) => {
                            written += w;
                            state.index_ += 1;
                            state.child_ = None;
                            state.stage_ = if state.index_ == state.values_.len() {
                                ArrayStage::Close
                            } else {
                                ArrayStage::Comma
                            };
                        }
                        Err(err) => {
                            return Err(err.rebase_(written, state.total_ + written));
                        }
                    }
                }
                ArrayStage::Done => {
                    state.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: state.total_,
                    });
                }
            }
        }
        state.total_ += written;
        // 元素正文长度由子 u64 编码器决定；父机器不知道确切剩余量，用 0
        // 表示「不确定」，让异步驱动可以一次借出尽可能大的窗口。
        let needed = match state.stage_ {
            ArrayStage::Open | ArrayStage::Comma | ArrayStage::Close => 1,
            ArrayStage::Element | ArrayStage::Done => 0,
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl<'v> TrEncoder<[u64]> for VecU64Encoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a>
        = VecU64EncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        VecU64EncodeMachine {
            state_: &mut self.state_,
            format_: &mut self.format_,
        }
    }
}
