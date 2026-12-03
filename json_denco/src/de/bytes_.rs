use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};

use super::{array_prefix_::ArrayStage, u64_::U64Decoder};
use crate::error_::{JsonDecodeError, JsonDecodeKind};

/// `[u8]` 的 JSON 数字数组解码器。
///
/// 目标 `Vec<u8, A>` 由解码器持有，状态机只推进数组阶段。分配器默认是
/// `Global`，也可以借用或持有一个 arena。
pub struct BytesDecoder<A: Allocator = Global> {
    values_: Vec<u8, A>,
    stage_: ArrayStage,
    child_: Option<U64Decoder>,
    total_: usize,
    element_start_: usize,
    done_: bool,
}

impl BytesDecoder {
    /// 用 `Global` 分配器构造一个空的字节数组解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> BytesDecoder<A> {
    /// 用指定分配器构造一个空的字节数组解码器。
    pub fn new_in(alloc: A) -> Self {
        BytesDecoder {
            values_: Vec::new_in(alloc),
            stage_: ArrayStage::Open,
            child_: None,
            total_: 0,
            element_start_: 0,
            done_: false,
        }
    }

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
                        // 记录元素的绝对起点；子状态机可能跨多次 feed，错误定位
                        // 不能使用当前段的相对偏移。
                        self.element_start_ = total_base + read;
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
                            let byte = match u8::try_from(value) {
                                Ok(byte) => byte,
                                Err(_) => {
                                    let read_err = self.element_start_.saturating_sub(total_base);
                                    return Err(JsonDecodeError::new_(
                                        JsonDecodeKind::NumberOverflow,
                                        read_err,
                                        self.element_start_,
                                    ));
                                }
                            };
                            self.values_.push(byte);
                            self.stage_ = ArrayStage::CommaOrEnd;
                        }
                        Err(err) => {
                            return Err(err.rebase_(read, total_base + read));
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
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        self.decoder_.feed_(rx)
    }
}

impl<A: Allocator> TrDecoder<[u8]> for BytesDecoder<A> {
    type Error = JsonDecodeError;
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
            Ok(self.values_)
        } else {
            Err(self)
        }
    }
}
