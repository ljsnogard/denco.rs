use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use super::{array_prefix_::ArrayStage, array_prefix_::feed_prefix_, u64_::U64Encoder};
use crate::error_::JsonEncodeError;

/// `[u64]` 的 JSON 编码器。
///
/// 数组元素由子 [`U64Encoder`] 推进；父编码器只保存数组游标与当前阶段。
pub struct VecU64Encoder<'v> {
    values_: &'v [u64],
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64Encoder>,
    total_: usize,
}

impl<'v> VecU64Encoder<'v> {
    /// 构造一个 `u64` 数组编码器。
    pub fn new(value: &'v [u64]) -> Self {
        VecU64Encoder {
            values_: value,
            index_: 0,
            stage_: ArrayStage::Open,
            child_: None,
            total_: 0,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, JsonEncodeError> {
        let mut written = 0usize;
        loop {
            if !feed_prefix_(&mut self.stage_, tx, &mut written, self.values_.is_empty()) {
                break;
            }
            match self.stage_ {
                ArrayStage::Element => {
                    if self.child_.is_none() {
                        let value = self.values_[self.index_];
                        self.child_ = Some(U64Encoder::new(value));
                    }
                    let outcome = match self.child_.as_mut() {
                        Some(child) => child.feed_(&mut tx[written..]),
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
                            self.index_ += 1;
                            self.child_ = None;
                            self.stage_ = if self.index_ == self.values_.len() {
                                ArrayStage::Close
                            } else {
                                ArrayStage::Comma
                            };
                        }
                        Err(err) => {
                            return Err(err.rebase_(written, self.total_ + written));
                        }
                    }
                }
                ArrayStage::Done => {
                    self.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: self.total_,
                    });
                }
                _ => continue,
            }
        }
        self.total_ += written;
        Ok(EncodeMachineStatus::Progress { written, needed: 1 })
    }
}

/// [`VecU64Encoder`] 的 sans-io 状态机。
pub struct VecU64EncodeMachine<'a, 'v> {
    encoder_: &'a mut VecU64Encoder<'v>,
}

impl TrEncodeMachine for VecU64EncodeMachine<'_, '_> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        self.encoder_.feed_(tx)
    }
}

impl<'v> TrEncoder<[u64]> for VecU64Encoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a>
        = VecU64EncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        VecU64EncodeMachine { encoder_: self }
    }
}
