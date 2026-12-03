use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use super::len_::invalid_tag_;
use crate::{
    error_::MpDecodeError,
    tag_::{
        BITS_PER_BYTE, FIXINT_MAX, TAG_LEN, TAG_UINT8, TAG_UINT16, TAG_UINT32, TAG_UINT64, WIDTH_1,
        WIDTH_2, WIDTH_4, WIDTH_8,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum U64Stage {
    Tag,
    Payload { width_: u8, pos_: u8 },
    Done,
}

/// `u64` 的 MessagePack 解码器。
///
/// 按 tag 选择 fixint / uint8 / uint16 / uint32 / uint64，payload 增量读取。
pub struct U64Decoder {
    value_: u64,
    stage_: U64Stage,
    total_: usize,
}

impl U64Decoder {
    /// 构造一个空的 `u64` 解码器。
    pub fn new() -> Self {
        U64Decoder {
            value_: 0,
            stage_: U64Stage::Tag,
            total_: 0,
        }
    }

    pub(crate) fn value_(&self) -> u64 {
        self.value_
    }

    pub(crate) fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let total_base = self.total_;
        let mut read = 0usize;
        loop {
            match self.stage_ {
                U64Stage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    match tag {
                        tag if tag <= FIXINT_MAX => {
                            self.value_ = tag as u64;
                            read += TAG_LEN as usize;
                            self.total_ += read;
                            self.stage_ = U64Stage::Done;
                            return Ok(DecodeMachineStatus::Success {
                                read,
                                sum: self.total_,
                            });
                        }
                        TAG_UINT8 => {
                            read += TAG_LEN as usize;
                            self.stage_ = U64Stage::Payload {
                                width_: WIDTH_1,
                                pos_: 0,
                            };
                        }
                        TAG_UINT16 => {
                            read += TAG_LEN as usize;
                            self.stage_ = U64Stage::Payload {
                                width_: WIDTH_2,
                                pos_: 0,
                            };
                        }
                        TAG_UINT32 => {
                            read += TAG_LEN as usize;
                            self.stage_ = U64Stage::Payload {
                                width_: WIDTH_4,
                                pos_: 0,
                            };
                        }
                        TAG_UINT64 => {
                            read += TAG_LEN as usize;
                            self.stage_ = U64Stage::Payload {
                                width_: WIDTH_8,
                                pos_: 0,
                            };
                        }
                        _ => {
                            return Err(invalid_tag_(read, total_base + read));
                        }
                    }
                }
                U64Stage::Payload { width_, pos_ } => {
                    let mut pos = pos_;
                    while pos < width_ {
                        let Some(&byte) = rx.get(read) else { break };
                        self.value_ = (self.value_ << BITS_PER_BYTE) | byte as u64;
                        pos += 1;
                        read += TAG_LEN as usize;
                    }
                    if pos == width_ {
                        self.total_ += read;
                        self.stage_ = U64Stage::Done;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.total_,
                        });
                    }
                    self.stage_ = U64Stage::Payload { width_, pos_: pos };
                    self.total_ += read;
                    return Ok(DecodeMachineStatus::Progress {
                        read,
                        needed: (width_ - pos) as usize,
                    });
                }
                U64Stage::Done => {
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

    fn done_(&self) -> bool {
        self.stage_ == U64Stage::Done
    }
}

impl Default for U64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`U64Decoder`] 的 sans-io 状态机。
pub struct U64DecodeMachine<'a> {
    decoder_: &'a mut U64Decoder,
}

impl TrDecodeMachine for U64DecodeMachine<'_> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        self.decoder_.feed_(rx)
    }
}

impl TrDecoder<u64> for U64Decoder {
    type Error = MpDecodeError;
    type Machine<'a>
        = U64DecodeMachine<'a>
    where
        Self: 'a;
    type Output = u64;

    fn machine(&mut self) -> Self::Machine<'_> {
        U64DecodeMachine { decoder_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_() {
            Ok(self.value_())
        } else {
            Err(self)
        }
    }
}
