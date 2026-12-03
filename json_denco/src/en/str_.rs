use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::error_::{JsonEncodeError, JsonEncodeKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Open,
    Body,
    Close,
    Done,
}

/// `str` 的 JSON 编码器。
///
/// 不保存字符串字节；`feed` 直接把值切片写进输出缓冲。当前实现只接受无需转义
/// 的字符串，遇到 `"`、`\` 或控制字符会通过 [`JsonEncodeKind::InvalidString`]
/// 失败。
pub struct StrEncoder<'v> {
    value_: &'v [u8],
    pos_: usize,
    stage_: StrStage,
    total_: usize,
}

impl<'v> StrEncoder<'v> {
    /// 构造一个字符串编码器。
    pub fn new(value: &'v str) -> Self {
        StrEncoder {
            value_: value.as_bytes(),
            pos_: 0,
            stage_: StrStage::Open,
            total_: 0,
        }
    }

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
        Ok(EncodeMachineStatus::Progress { written, needed: 1 })
    }
}

/// [`StrEncoder`] 的 sans-io 状态机。
///
/// 机器只持有编码器引用；字符串切片、当前位置与阶段都由编码器保存。
pub struct StrEncodeMachine<'a, 'v> {
    encoder_: &'a mut StrEncoder<'v>,
}

impl TrEncodeMachine for StrEncodeMachine<'_, '_> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        self.encoder_.feed_(tx)
    }
}

impl<'v> TrEncoder<str> for StrEncoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a>
        = StrEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        StrEncodeMachine { encoder_: self }
    }
}
