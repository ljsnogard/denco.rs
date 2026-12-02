//! JSON 基础类型编码器。
//!
//! 每个类型有自己的编码状态机；容器只持有子状态机和游标，不预生成整个值。
//! `u64` 的十进制数字按位计算（不缓冲），`str` 直接对准值切片写出（不缓冲），
//! 数组由父状态机反复调用子状态机的 `feed` 推进。

use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::error_::{JsonEncodeError, JsonEncodeKind};

const POW10: [u64; 20] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
    100_000_000_000,
    1_000_000_000_000,
    10_000_000_000_000,
    100_000_000_000_000,
    1_000_000_000_000_000,
    10_000_000_000_000_000,
    100_000_000_000_000_000,
    1_000_000_000_000_000_000,
    10_000_000_000_000_000_000,
];

fn digits_len_(value: u64) -> u8 {
    let mut len = 1u8;
    let mut rest = value;
    while rest >= 10 {
        rest /= 10;
        len += 1;
    }
    len
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// u64
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `u64` 的 JSON 编码器。
pub struct JsonU64Encoder {
    state_: JsonU64EncodeState,
}

impl JsonU64Encoder {
    /// 构造一个 `u64` 编码器。
    pub fn new(value: u64) -> Self {
        JsonU64Encoder {
            state_: JsonU64EncodeState::new_(value),
        }
    }
}

/// [`JsonU64Encoder`] 持有的编码状态。
///
/// 不保存数字字节；`feed` 按位从 `value_` 计算出下一个十进制数字。
pub struct JsonU64EncodeState {
    value_: u64,
    len_: u8,
    pos_: u8,
}

impl JsonU64EncodeState {
    fn new_(value: u64) -> Self {
        JsonU64EncodeState {
            value_: value,
            len_: digits_len_(value),
            pos_: 0,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, JsonEncodeError> {
        let mut written = 0usize;
        while (self.pos_ as usize) < (self.len_ as usize) && written < tx.len() {
            let exponent = self.len_ - 1 - self.pos_;
            let digit = (self.value_ / POW10[exponent as usize]) % 10;
            tx[written] = b'0' + digit as u8;
            written += 1;
            self.pos_ += 1;
        }
        if self.pos_ == self.len_ {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: self.pos_ as usize,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: (self.len_ - self.pos_) as usize,
            })
        }
    }
}

impl TrEncodeMachine for &mut JsonU64EncodeState {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        (*self).feed_(tx)
    }
}

impl TrEncoder<u64> for JsonU64Encoder {
    type Error = JsonEncodeError;
    type Machine<'a> = &'a mut JsonU64EncodeState where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// str
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `str` 的 JSON 编码器。
pub struct JsonStrEncoder<'v> {
    state_: JsonStrEncodeState<'v>,
}

impl<'v> JsonStrEncoder<'v> {
    /// 构造一个字符串编码器。
    pub fn new(value: &'v str) -> Self {
        JsonStrEncoder {
            state_: JsonStrEncodeState {
                value_: value.as_bytes(),
                pos_: 0,
                stage_: StrStage::Open,
                total_: 0,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Open,
    Body,
    Close,
    Done,
}

/// [`JsonStrEncoder`] 持有的编码状态。
///
/// 不保存字符串字节；`feed` 直接把 `value_` 的切片写进 `tx`。
pub struct JsonStrEncodeState<'v> {
    value_: &'v [u8],
    pos_: usize,
    stage_: StrStage,
    total_: usize,
}

impl<'v> JsonStrEncodeState<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, JsonEncodeError> {
        let total_base = self.total_;
        let mut written = 0usize;
        loop {
            match self.stage_ {
                StrStage::Open => {
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = b'"';
                    written += 1;
                    self.stage_ = StrStage::Body;
                }
                StrStage::Body => {
                    while self.pos_ < self.value_.len() {
                        if written == tx.len() {
                            break;
                        }
                        let byte = self.value_[self.pos_];
                        if byte == b'"' || byte == b'\\' || byte < 0x20 {
                            return Err(JsonEncodeError::new_(
                                JsonEncodeKind::InvalidString,
                                written,
                                total_base + written,
                            ));
                        }
                        tx[written] = byte;
                        written += 1;
                        self.pos_ += 1;
                    }
                    if self.pos_ < self.value_.len() {
                        break;
                    }
                    self.stage_ = StrStage::Close;
                }
                StrStage::Close => {
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = b'"';
                    written += 1;
                    self.stage_ = StrStage::Done;
                }
                StrStage::Done => {
                    self.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: self.total_,
                    });
                }
            }
        }
        self.total_ += written;
        Ok(EncodeMachineStatus::Progress {
            written,
            needed: 1,
        })
    }
}

impl<'v> TrEncodeMachine for &mut JsonStrEncodeState<'v> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        (*self).feed_(tx)
    }
}

impl<'v> TrEncoder<str> for JsonStrEncoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a> = &'a mut JsonStrEncodeState<'v> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }
}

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
    child_: Option<JsonU64EncodeState>,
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
                        self.child_ = Some(JsonU64EncodeState::new_(value));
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
    child_: Option<JsonU64EncodeState>,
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
                        self.child_ = Some(JsonU64EncodeState::new_(value));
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
