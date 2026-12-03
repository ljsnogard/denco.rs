//! JSON 基础类型编码器。
//!
//! 每个类型有自己的编码状态机；容器只持有子状态机和游标，不预生成整个值。
//! `u64` 的十进制数字按位计算（不缓冲），`str` 直接对准值切片写出（不缓冲），
//! 数组由父状态机反复调用子状态机的 `feed` 推进。

use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::error_::{JsonEncodeError, JsonEncodeKind};


// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u8] / [u64] 的公共数组阶段
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayStage {
    Open,
    Element,
    Comma,
    Close,
    Done,
}

fn feed_array_prefix_(
    stage: &mut ArrayStage,
    tx: &mut [u8],
    written: &mut usize,
    close: bool,
) -> bool {
    if *written == tx.len() {
        return false;
    }
    match stage {
        ArrayStage::Open => {
            tx[*written] = b'[';
            *written += 1;
            *stage = if close {
                ArrayStage::Close
            } else {
                ArrayStage::Element
            };
            true
        }
        ArrayStage::Comma => {
            tx[*written] = b',';
            *written += 1;
            *stage = ArrayStage::Element;
            true
        }
        ArrayStage::Close => {
            tx[*written] = b']';
            *written += 1;
            *stage = ArrayStage::Done;
            true
        }
        _ => true,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u8]
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `[u8]` 的 JSON 编码器（数字数组）。
pub struct JsonBytesEncoder<'v> {
    state_: JsonBytesEncodeState<'v>,
}

impl<'v> JsonBytesEncoder<'v> {
    /// 构造一个字节数组编码器。
    pub fn new(value: &'v [u8]) -> Self {
        JsonBytesEncoder {
            state_: JsonBytesEncodeState {
                values_: value,
                index_: 0,
                stage_: ArrayStage::Open,
                child_: None,
                total_: 0,
            },
        }
    }
}

/// [`JsonBytesEncoder`] 持有的编码状态。
pub struct JsonBytesEncodeState<'v> {
    values_: &'v [u8],
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64EncodeMachine>,
    total_: usize,
}

impl<'v> JsonBytesEncodeState<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, JsonEncodeError> {
        let mut written = 0usize;
        loop {
            if !feed_array_prefix_(
                &mut self.stage_,
                tx,
                &mut written,
                self.values_.is_empty(),
            ) {
                break;
            }
            match self.stage_ {
                ArrayStage::Element => {
                    if self.child_.is_none() {
                        let value = self.values_[self.index_] as u64;
                        self.child_ = Some(U64EncodeMachine::new_(value));
                    }
                    let outcome = match self.child_.as_mut() {
                        Some(child) => child.feed_(&mut tx[written..]),
                        None => break,
                    };
                    match outcome {
                        Ok(EncodeMachineStatus::Progress { written: w, needed: _ }) => {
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
                            return Err(err.shift_(written, self.total_ + written));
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
        Ok(EncodeMachineStatus::Progress {
            written,
            needed: 1,
        })
    }
}

impl<'v> TrEncodeMachine for &mut JsonBytesEncodeState<'v> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        (*self).feed_(tx)
    }
}

impl<'v> TrEncoder<[u8]> for JsonBytesEncoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a> = &'a mut JsonBytesEncodeState<'v> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u64]
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `[u64]` 的 JSON 编码器。
pub struct JsonVecU64Encoder<'v> {
    state_: JsonVecU64EncodeState<'v>,
}

impl<'v> JsonVecU64Encoder<'v> {
    /// 构造一个 `u64` 数组编码器。
    pub fn new(value: &'v [u64]) -> Self {
        JsonVecU64Encoder {
            state_: JsonVecU64EncodeState {
                values_: value,
                index_: 0,
                stage_: ArrayStage::Open,
                child_: None,
                total_: 0,
            },
        }
    }
}

/// [`JsonVecU64Encoder`] 持有的编码状态。
pub struct JsonVecU64EncodeState<'v> {
    values_: &'v [u64],
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64EncodeMachine>,
    total_: usize,
}

impl<'v> JsonVecU64EncodeState<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, JsonEncodeError> {
        let mut written = 0usize;
        loop {
            if !feed_array_prefix_(
                &mut self.stage_,
                tx,
                &mut written,
                self.values_.is_empty(),
            ) {
                break;
            }
            match self.stage_ {
                ArrayStage::Element => {
                    if self.child_.is_none() {
                        let value = self.values_[self.index_];
                        self.child_ = Some(U64EncodeMachine::new_(value));
                    }
                    let outcome = match self.child_.as_mut() {
                        Some(child) => child.feed_(&mut tx[written..]),
                        None => break,
                    };
                    match outcome {
                        Ok(EncodeMachineStatus::Progress { written: w, needed: _ }) => {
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
                            return Err(err.shift_(written, self.total_ + written));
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
        Ok(EncodeMachineStatus::Progress {
            written,
            needed: 1,
        })
    }
}

impl<'v> TrEncodeMachine for &mut JsonVecU64EncodeState<'v> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        (*self).feed_(tx)
    }
}

impl<'v> TrEncoder<[u64]> for JsonVecU64Encoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a> = &'a mut JsonVecU64EncodeState<'v> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }
}
