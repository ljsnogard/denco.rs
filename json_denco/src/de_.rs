//! JSON 基础类型解码器。
//!
//! 每个类型有自己的解码状态机；容器只持有子状态机和游标，不把整个值解析完
//! 再返回。`u64` 遇到第一个非数字字节就 `Success`（不消费该字节），由父机器
//! 或调用方决定它是 `,`、`]` 还是非法分隔符。没有 `feed_eof`：帧边界由调用方
//! 负责。

use abs_denco::de::{
    DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder, TrDecodeMachine,
    TrDecoder,
};

use crate::error_::{JsonDecodeError, JsonDecodeKind};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 数组公共阶段
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayStage {
    Open,
    FirstOrEnd,
    Element,
    CommaOrEnd,
    Done,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u8]
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `[u8]` 的 JSON 数字数组解码器。
pub struct BytesDecoder {
    machine_: BytesDecodeMachine,
}

impl BytesDecoder {
    /// 构造一个空的字节数组解码器。
    pub fn new() -> Self {
        BytesDecoder {
            machine_: BytesDecodeMachine {
                values_: Vec::new(),
                index_: 0,
                stage_: ArrayStage::Open,
                child_: None,
                total_: 0,
                element_start_: 0,
                done_: false,
            },
        }
    }
}

impl Default for BytesDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonBytesDecoder`] 持有的解码状态。
pub struct BytesDecodeMachine {
    values_: Vec<u8>,
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64DecodeMachine>,
    total_: usize,
    element_start_: usize,
    done_: bool,
}

impl BytesDecodeMachine {
    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
        let total_base = self.total_;
        let mut read = 0usize;
        loop {
            match self.stage_ {
                ArrayStage::Open => match rx.get(read) {
                    Some(&b'[') => {
                        read += 1;
                        self.stage_ = ArrayStage::FirstOrEnd;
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
                        self.stage_ = ArrayStage::Done;
                        self.total_ += read;
                        self.done_ = true;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.total_,
                        });
                    }
                    Some(_) => self.stage_ = ArrayStage::Element,
                    None => break,
                },
                ArrayStage::Element => {
                    if self.child_.is_none() {
                        self.element_start_ = read;
                        self.child_ = Some(U64DecodeMachine {
                            value_: 0,
                            consumed_: 0,
                            done_: false,
                        });
                    }
                    let outcome = match self.child_.as_mut() {
                        Some(child) => child.feed_(&rx[read..]),
                        None => break,
                    };
                    match outcome {
                        Ok(DecodeMachineStatus::Progress { read: r, needed: _ }) => {
                            read += r;
                            self.total_ += read;
                            return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                        }
                        Ok(DecodeMachineStatus::Success { read: r, sum: _ }) => {
                            read += r;
                            let value = match self.child_.take() {
                                Some(child) => child.value_(),
                                None => 0,
                            };
                            let byte = match u8::try_from(value) {
                                Ok(byte) => byte,
                                Err(_) => {
                                    return Err(JsonDecodeError::new_(
                                        JsonDecodeKind::NumberOverflow,
                                        self.element_start_,
                                        total_base + self.element_start_,
                                    ));
                                }
                            };
                            self.values_.push(byte);
                            self.index_ += 1;
                            self.stage_ = ArrayStage::CommaOrEnd;
                        }
                        Err(err) => {
                            return Err(err.shift_(read, total_base + read));
                        }
                    }
                }
                ArrayStage::CommaOrEnd => match rx.get(read) {
                    Some(&b',') => {
                        read += 1;
                        self.stage_ = ArrayStage::Element;
                    }
                    Some(&b']') => {
                        read += 1;
                        self.stage_ = ArrayStage::Done;
                        self.total_ += read;
                        self.done_ = true;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.total_,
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
                    self.total_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.total_,
                    });
                }
            }
        }
        self.total_ += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 1 })
    }
}

impl TrDecodeMachine for &mut BytesDecodeMachine {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<[u8]> for BytesDecoder {
    type Error = JsonDecodeError;
    type Machine<'a> = &'a mut BytesDecodeMachine where Self: 'a;
    type Output = Vec<u8>;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.machine_
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.machine_.done_ {
            Ok(core::mem::take(&mut self.machine_.values_))
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u64]
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `[u64]` 的 JSON 数组解码器。这是一个仅用于验证类型体系的临时类型，应该要被
/// 正式的实现代码替换。
pub struct VecU64Decoder {
    machine_: VecU64DecodeMachine,
}

impl VecU64Decoder {
    /// 构造一个空的 `u64` 数组解码器。
    pub fn new() -> Self {
        VecU64Decoder {
            machine_: VecU64DecodeMachine {
                values_: Vec::new(),
                index_: 0,
                stage_: ArrayStage::Open,
                child_: None,
                total_: 0,
                done_: false,
            },
        }
    }
}

impl Default for VecU64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonVecU64Decoder`] 持有的解码状态。
pub struct VecU64DecodeMachine {
    values_: Vec<u64>,
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64DecodeMachine>,
    total_: usize,
    done_: bool,
}

impl VecU64DecodeMachine {
    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
        let total_base = self.total_;
        let mut read = 0usize;
        loop {
            match self.stage_ {
                ArrayStage::Open => match rx.get(read) {
                    Some(&b'[') => {
                        read += 1;
                        self.stage_ = ArrayStage::FirstOrEnd;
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
                        self.stage_ = ArrayStage::Done;
                        self.total_ += read;
                        self.done_ = true;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.total_,
                        });
                    }
                    Some(_) => self.stage_ = ArrayStage::Element,
                    None => break,
                },
                ArrayStage::Element => {
                    if self.child_.is_none() {
                        self.child_ = Some(U64DecodeMachine {
                            value_: 0,
                            consumed_: 0,
                            done_: false,
                        });
                    }
                    let outcome = match self.child_.as_mut() {
                        Some(child) => child.feed_(&rx[read..]),
                        None => break,
                    };
                    match outcome {
                        Ok(DecodeMachineStatus::Progress { read: r, needed: _ }) => {
                            read += r;
                            self.total_ += read;
                            return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                        }
                        Ok(DecodeMachineStatus::Success { read: r, sum: _ }) => {
                            read += r;
                            let value = match self.child_.take() {
                                Some(child) => child.value_(),
                                None => 0,
                            };
                            self.values_.push(value);
                            self.index_ += 1;
                            self.stage_ = ArrayStage::CommaOrEnd;
                        }
                        Err(err) => {
                            return Err(err.shift_(read, total_base + read));
                        }
                    }
                }
                ArrayStage::CommaOrEnd => match rx.get(read) {
                    Some(&b',') => {
                        read += 1;
                        self.stage_ = ArrayStage::Element;
                    }
                    Some(&b']') => {
                        read += 1;
                        self.stage_ = ArrayStage::Done;
                        self.total_ += read;
                        self.done_ = true;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.total_,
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
                    self.total_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.total_,
                    });
                }
            }
        }
        self.total_ += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 1 })
    }
}

impl TrDecodeMachine for &mut VecU64DecodeMachine {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<[u64]> for VecU64Decoder {
    type Error = JsonDecodeError;
    type Machine<'a> = &'a mut VecU64DecodeMachine where Self: 'a;
    type Output = Vec<u64>;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.machine_
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.machine_.done_ {
            Ok(core::mem::take(&mut self.machine_.values_))
        } else {
            Err(self)
        }
    }
}
