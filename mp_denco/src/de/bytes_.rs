use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use super::len_::{LenBytes, invalid_tag_};
use crate::{
    error_::MpDecodeError,
    tag_::{BITS_PER_BYTE, TAG_BIN8, TAG_BIN16, TAG_BIN32, TAG_LEN},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Body,
    Done,
}

/// `[u8]` 的 MessagePack `bin` 解码器。
///
/// 目标 `Vec<u8, A>` 由解码器持有，状态机只保存阶段与进度。分配器默认是
/// `Global`，也可以借用或持有一个 arena。
pub struct BytesDecoder<A: Allocator = Global> {
    bytes_: Vec<u8, A>,
    stage_: BinStage,
    len_: u32,
    remaining_: usize,
    total_: usize,
    done_: bool,
}

impl BytesDecoder {
    /// 用 `Global` 分配器构造一个空的 `bin` 解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> BytesDecoder<A> {
    /// 用指定分配器构造一个空的 `bin` 解码器。
    pub fn new_in(alloc: A) -> Self {
        BytesDecoder {
            bytes_: Vec::new_in(alloc),
            stage_: BinStage::Tag,
            len_: 0,
            remaining_: 0,
            total_: 0,
            done_: false,
        }
    }

    fn finish_body_(&mut self, read: usize) -> Result<DecodeMachineStatus, MpDecodeError> {
        self.done_ = true;
        self.stage_ = BinStage::Done;
        self.total_ += read;
        Ok(DecodeMachineStatus::Success {
            read,
            sum: self.total_,
        })
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let total_base = self.total_;
        let mut read = 0usize;
        loop {
            match self.stage_ {
                BinStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_BIN8 => {
                            self.stage_ = BinStage::Header {
                                kind_: LenBytes::One,
                                pos_: 0,
                            };
                        }
                        TAG_BIN16 => {
                            self.stage_ = BinStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_BIN32 => {
                            self.stage_ = BinStage::Header {
                                kind_: LenBytes::Four,
                                pos_: 0,
                            };
                        }
                        _ => {
                            let tag_pos = read - TAG_LEN as usize;
                            return Err(invalid_tag_(tag_pos, total_base + tag_pos));
                        }
                    }
                }
                BinStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        self.len_ = (self.len_ << BITS_PER_BYTE) | byte as u32;
                        read += 1;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        self.remaining_ = self.len_ as usize;
                        self.stage_ = BinStage::Body;
                        if self.remaining_ == 0 {
                            return self.finish_body_(read);
                        }
                    } else {
                        self.stage_ = BinStage::Header { kind_, pos_: pos };
                        self.total_ += read;
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    }
                }
                BinStage::Body => {
                    let take = core::cmp::min(self.remaining_, rx.len() - read);
                    self.bytes_.extend_from_slice(&rx[read..read + take]);
                    self.remaining_ -= take;
                    read += take;
                    if self.remaining_ == 0 {
                        return self.finish_body_(read);
                    }
                    self.total_ += read;
                    return Ok(DecodeMachineStatus::Progress {
                        read,
                        needed: self.remaining_,
                    });
                }
                BinStage::Done => {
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

impl<A: Allocator + Default> Default for BytesDecoder<A> {
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

/// [`BytesDecoder`] 的 sans-io 状态机。
pub struct BytesDecodeMachine<'a, A: Allocator = Global> {
    decoder_: &'a mut BytesDecoder<A>,
}

impl<A: Allocator> TrDecodeMachine for BytesDecodeMachine<'_, A> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        self.decoder_.feed_(rx)
    }
}

impl<A: Allocator> TrDecoder<[u8]> for BytesDecoder<A> {
    type Error = MpDecodeError;
    type Machine<'a>
        = BytesDecodeMachine<'a, A>
    where
        Self: 'a;
    type Output = Vec<u8, A>;

    fn machine(&mut self) -> Self::Machine<'_> {
        BytesDecodeMachine { decoder_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.bytes_)
        } else {
            Err(self)
        }
    }
}
