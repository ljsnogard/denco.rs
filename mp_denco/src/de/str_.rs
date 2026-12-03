use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};
use abs_str::String;

use super::len_::{LenBytes, invalid_tag_};
use crate::{
    error_::{MpDecodeError, MpDecodeKind},
    tag_::{
        BITS_PER_BYTE, FIXSTR_LEN_MASK, TAG_FIXSTR_MAX, TAG_FIXSTR_MIN, TAG_LEN, TAG_STR8,
        TAG_STR16, TAG_STR32,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Body,
    Done,
}

/// `str` 的 owned MessagePack 解码器。
///
/// 目标字符串由解码器持有，状态机只保存阶段与进度。body 先追加到解码器的
/// 字节缓冲，读完后再校验 UTF-8 并转成 [`String<A>`]。分配器默认是 `Global`。
pub struct StrDecoder<A: Allocator = Global> {
    bytes_: Option<Vec<u8, A>>,
    value_: Option<String<A>>,
    stage_: StrStage,
    len_: u32,
    remaining_: usize,
    total_: usize,
    string_start_: usize,
}

impl StrDecoder {
    /// 用 `Global` 分配器构造一个空的字符串解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> StrDecoder<A> {
    /// 用指定分配器构造一个空的字符串解码器。
    pub fn new_in(alloc: A) -> Self {
        StrDecoder {
            bytes_: Some(Vec::new_in(alloc)),
            value_: None,
            stage_: StrStage::Tag,
            len_: 0,
            remaining_: 0,
            total_: 0,
            string_start_: 0,
        }
    }

    fn finish_body_(&mut self, read: usize) -> Result<DecodeMachineStatus, MpDecodeError> {
        let total = self.total_ + read;
        let Some(bytes) = self.bytes_.take() else {
            return Err(MpDecodeError::new_(MpDecodeKind::InvalidUtf8, read, total));
        };
        match String::from_utf8_in(bytes) {
            Ok(text) => {
                self.value_ = Some(text);
                self.stage_ = StrStage::Done;
                self.total_ = total;
                Ok(DecodeMachineStatus::Success { read, sum: total })
            }
            Err(err) => {
                let invalid_abs = self.string_start_ + err.valid_up_to();
                let read_err = invalid_abs.saturating_sub(self.total_);
                Err(MpDecodeError::new_(
                    MpDecodeKind::InvalidUtf8,
                    read_err,
                    invalid_abs,
                ))
            }
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let total_base = self.total_;
        let mut read = 0usize;
        loop {
            match self.stage_ {
                StrStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_FIXSTR_MIN..=TAG_FIXSTR_MAX => {
                            self.len_ = (tag & FIXSTR_LEN_MASK) as u32;
                            self.remaining_ = self.len_ as usize;
                            self.string_start_ = total_base + read;
                            self.stage_ = StrStage::Body;
                            if self.remaining_ == 0 {
                                return self.finish_body_(read);
                            }
                        }
                        TAG_STR8 => {
                            self.stage_ = StrStage::Header {
                                kind_: LenBytes::One,
                                pos_: 0,
                            };
                        }
                        TAG_STR16 => {
                            self.stage_ = StrStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_STR32 => {
                            self.stage_ = StrStage::Header {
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
                StrStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        self.len_ = (self.len_ << BITS_PER_BYTE) | byte as u32;
                        read += 1;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        self.remaining_ = self.len_ as usize;
                        self.string_start_ = total_base + read;
                        self.stage_ = StrStage::Body;
                        if self.remaining_ == 0 {
                            return self.finish_body_(read);
                        }
                    } else {
                        self.stage_ = StrStage::Header { kind_, pos_: pos };
                        self.total_ += read;
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    }
                }
                StrStage::Body => {
                    let take = core::cmp::min(self.remaining_, rx.len() - read);
                    if let Some(bytes) = self.bytes_.as_mut() {
                        bytes.extend_from_slice(&rx[read..read + take]);
                    }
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
                StrStage::Done => {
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
        self.stage_ == StrStage::Done
    }
}

impl<A: Allocator + Default> Default for StrDecoder<A> {
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

/// [`StrDecoder`] 的 sans-io 状态机。
pub struct StrDecodeMachine<'a, A: Allocator = Global> {
    decoder_: &'a mut StrDecoder<A>,
}

impl<A: Allocator> TrDecodeMachine for StrDecodeMachine<'_, A> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        self.decoder_.feed_(rx)
    }
}

impl<A: Allocator> TrDecoder<str> for StrDecoder<A> {
    type Error = MpDecodeError;
    type Machine<'a>
        = StrDecodeMachine<'a, A>
    where
        Self: 'a;
    type Output = String<A>;

    fn machine(&mut self) -> Self::Machine<'_> {
        StrDecodeMachine { decoder_: self }
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.done_() {
            self.value_.take().ok_or(self)
        } else {
            Err(self)
        }
    }
}
