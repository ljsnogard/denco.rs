use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use super::{
    len_::{LenBytes, invalid_tag_},
    u64_::U64Decoder,
};
use crate::{
    error_::MpDecodeError,
    tag_::{
        BITS_PER_BYTE, FIXARRAY_LEN_MASK, TAG_ARRAY16, TAG_ARRAY32, TAG_FIXARRAY_MAX,
        TAG_FIXARRAY_MIN, TAG_LEN,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Elements,
    Done,
}

/// `[u64]` 的 MessagePack `array` 解码器。
///
/// 目标 `Vec<u64, A>` 由解码器持有，元素由子 [`U64Decoder`] 推进。
pub struct VecU64Decoder<A: Allocator = Global> {
    values_: Vec<u64, A>,
    stage_: ArrayStage,
    len_: u32,
    index_: usize,
    child_: Option<U64Decoder>,
    total_: usize,
    done_: bool,
}

impl VecU64Decoder {
    /// 用 `Global` 分配器构造一个空的 `array` 解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> VecU64Decoder<A> {
    /// 用指定分配器构造一个空的 `array` 解码器。
    pub fn new_in(alloc: A) -> Self {
        VecU64Decoder {
            values_: Vec::new_in(alloc),
            stage_: ArrayStage::Tag,
            len_: 0,
            index_: 0,
            child_: None,
            total_: 0,
            done_: false,
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let total_base = self.total_;
        let mut read = 0usize;
        loop {
            match self.stage_ {
                ArrayStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_FIXARRAY_MIN..=TAG_FIXARRAY_MAX => {
                            self.len_ = (tag & FIXARRAY_LEN_MASK) as u32;
                            self.index_ = 0;
                            self.stage_ = if self.len_ == 0 {
                                ArrayStage::Done
                            } else {
                                ArrayStage::Elements
                            };
                            if self.len_ == 0 {
                                self.done_ = true;
                                self.total_ += read;
                                return Ok(DecodeMachineStatus::Success {
                                    read,
                                    sum: self.total_,
                                });
                            }
                        }
                        TAG_ARRAY16 => {
                            self.stage_ = ArrayStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_ARRAY32 => {
                            self.stage_ = ArrayStage::Header {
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
                ArrayStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        self.len_ = (self.len_ << BITS_PER_BYTE) | byte as u32;
                        read += 1;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        self.index_ = 0;
                        self.stage_ = if self.len_ == 0 {
                            ArrayStage::Done
                        } else {
                            ArrayStage::Elements
                        };
                        if self.len_ == 0 {
                            self.done_ = true;
                            self.total_ += read;
                            return Ok(DecodeMachineStatus::Success {
                                read,
                                sum: self.total_,
                            });
                        }
                    } else {
                        self.stage_ = ArrayStage::Header { kind_, pos_: pos };
                        self.total_ += read;
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    }
                }
                ArrayStage::Elements => {
                    if self.index_ >= self.len_ as usize {
                        self.stage_ = ArrayStage::Done;
                        self.done_ = true;
                        self.total_ += read;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.total_,
                        });
                    }
                    if self.child_.is_none() {
                        self.child_ = Some(U64Decoder::new());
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
                        }
                        Err(err) => {
                            return Err(err.rebase_(read, total_base + read));
                        }
                    }
                }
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

impl<A: Allocator + Default> Default for VecU64Decoder<A> {
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

/// [`VecU64Decoder`] 的 sans-io 状态机。
pub struct VecU64DecodeMachine<'a, A: Allocator = Global> {
    decoder_: &'a mut VecU64Decoder<A>,
}

impl<A: Allocator> TrDecodeMachine for VecU64DecodeMachine<'_, A> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        self.decoder_.feed_(rx)
    }
}

impl<A: Allocator> TrDecoder<[u64]> for VecU64Decoder<A> {
    type Error = MpDecodeError;
    type Machine<'a>
        = VecU64DecodeMachine<'a, A>
    where
        Self: 'a;
    type Output = Vec<u64, A>;

    fn machine(&mut self) -> Self::Machine<'_> {
        VecU64DecodeMachine { decoder_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.values_)
        } else {
            Err(self)
        }
    }
}
