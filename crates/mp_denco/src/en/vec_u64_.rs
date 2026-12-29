use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use super::u64_::U64Encoder;
use crate::{error_::MpEncodeError, format_::EncodeFormat};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayStage {
    Header,
    Element,
    Done,
}

/// `[u64]` MessagePack `array` 编码的持久状态。
struct VecU64EncodeState<'v> {
    values_: &'v [u64],
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64Encoder>,
    total_: usize,
}

/// `[u64]` 的 MessagePack `array` 编码器。
///
/// 编码器只保存输入引用与编码状态，不实现推进逻辑；推进由
/// [`VecU64EncodeMachine`] 完成。
pub struct VecU64Encoder<'v> {
    state_: VecU64EncodeState<'v>,
    format_: EncodeFormat,
}

impl<'v> VecU64Encoder<'v> {
    /// 构造一个 `array` 编码器。
    pub fn new(value: &'v [u64]) -> Self {
        let mut format = EncodeFormat::new_();
        let _ = format.begin_array(value.len());
        VecU64Encoder {
            state_: VecU64EncodeState {
                values_: value,
                index_: 0,
                stage_: ArrayStage::Header,
                child_: None,
                total_: 0,
            },
            format_: format,
        }
    }
}

/// [`VecU64Encoder`] 的 sans-io 状态机。
pub struct VecU64EncodeMachine<'a, 'v> {
    state_: &'a mut VecU64EncodeState<'v>,
    format_: &'a mut EncodeFormat,
}

impl TrEncodeMachine for VecU64EncodeMachine<'_, '_> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let format = &mut *self.format_;
        if let Some(kind) = format.array_error_() {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let mut written = 0usize;
        loop {
            if state.stage_ == ArrayStage::Header {
                written += format.write_array_header(&mut tx[written..]);
                if !format.array_header_done_() {
                    break;
                }
                state.stage_ = if state.values_.is_empty() {
                    ArrayStage::Done
                } else {
                    ArrayStage::Element
                };
                continue;
            }
            match state.stage_ {
                ArrayStage::Header => continue,
                ArrayStage::Element => {
                    if state.index_ >= state.values_.len() {
                        state.stage_ = ArrayStage::Done;
                        continue;
                    }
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
        let needed = if state.stage_ == ArrayStage::Header {
            format.array_header_needed_()
        } else {
            // 元素正文长度由子 u64 编码器决定；0 表示不确定。
            0
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl<'v> TrEncoder<[u64]> for VecU64Encoder<'v> {
    type Error = MpEncodeError;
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
