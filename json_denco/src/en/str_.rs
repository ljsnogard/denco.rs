use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::error_::{JsonEncodeError, JsonEncodeErrKind};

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
                                JsonEncodeErrKind::InvalidString,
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
