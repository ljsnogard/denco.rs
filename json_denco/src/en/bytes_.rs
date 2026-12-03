use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use super::{array_prefix_::ArrayStage, array_prefix_::feed_prefix_, u64_::U64Encoder};
use crate::error_::JsonEncodeError;

/// `[u8]` 的 JSON 编码器。
///
/// JSON 没有二进制类型，因此按数字数组编码，例如 `[1,2,3]`。元素由子
/// [`U64Encoder`] 推进，父编码器只保存数组游标与当前阶段。
pub struct BytesEncoder<'v> {
    values_: &'v [u8],
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64Encoder>,
    total_: usize,
}

impl<'v> BytesEncoder<'v> {
    /// 构造一个字节数组编码器。
    pub fn new(value: &'v [u8]) -> Self {
        BytesEncoder {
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
                        let value = self.values_[self.index_] as u64;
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

/// [`BytesEncoder`] 的 sans-io 状态机。
pub struct BytesEncodeMachine<'a, 'v> {
    encoder_: &'a mut BytesEncoder<'v>,
}

impl TrEncodeMachine for BytesEncodeMachine<'_, '_> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        self.encoder_.feed_(tx)
    }
}

impl<'v> TrEncoder<[u8]> for BytesEncoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a>
        = BytesEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        BytesEncodeMachine { encoder_: self }
    }
}
