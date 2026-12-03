use alloc::alloc::Global;
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};
use abs_str::String;

use crate::error_::{JsonDecodeError, JsonDecodeKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Open,
    Body,
    Escape,
    Done,
}

/// `str` 的 owned JSON 解码器。
///
/// 目标字符串由解码器持有，状态机只保存阶段与进度。分配器按
/// `&'alloc Arena` / `Arena` / `Global` 三级选择；默认是 `Global`。
///
/// 当前实现只接受 ASCII 正文，其它字节按非法语法处理；完整 UTF-8 与 `\uXXXX`
/// 转义留待后续按格式细节补齐。
pub struct StrDecoder<A: Allocator = Global> {
    value_: String<A>,
    stage_: StrStage,
    total_: usize,
    done_: bool,
}

impl StrDecoder {
    /// 用 `Global` 分配器构造一个空的字符串解码器。
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl<A: Allocator> StrDecoder<A> {
    /// 用指定分配器构造一个空的字符串解码器。
    ///
    /// `alloc` 可以是 `&'alloc Arena`（借用 arena）、`Arena`（持有分配器句柄）
    /// 或 [`Global`]。
    pub fn new_in(alloc: A) -> Self {
        StrDecoder {
            value_: String::new_in(alloc),
            stage_: StrStage::Open,
            total_: 0,
            done_: false,
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
        let total_base = self.total_;
        let mut read = 0usize;
        loop {
            match self.stage_ {
                StrStage::Open => match rx.get(read) {
                    Some(&b'"') => {
                        read += 1;
                        self.stage_ = StrStage::Body;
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
                StrStage::Body => match rx.get(read) {
                    None => break,
                    Some(&b'"') => {
                        read += 1;
                        self.stage_ = StrStage::Done;
                        self.total_ += read;
                        self.done_ = true;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.total_,
                        });
                    }
                    Some(&b'\\') => {
                        read += 1;
                        self.stage_ = StrStage::Escape;
                    }
                    Some(&byte) if byte < 0x20 => {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            read,
                            total_base + read,
                        ));
                    }
                    Some(&byte) if byte.is_ascii() => {
                        self.value_.push(byte as char);
                        read += 1;
                    }
                    Some(_) => {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            read,
                            total_base + read,
                        ));
                    }
                },
                StrStage::Escape => match rx.get(read) {
                    None => break,
                    Some(&b'"') => {
                        self.value_.push('"');
                        read += 1;
                        self.stage_ = StrStage::Body;
                    }
                    Some(&b'\\') => {
                        self.value_.push('\\');
                        read += 1;
                        self.stage_ = StrStage::Body;
                    }
                    Some(&b'n') => {
                        self.value_.push('\n');
                        read += 1;
                        self.stage_ = StrStage::Body;
                    }
                    Some(&b't') => {
                        self.value_.push('\t');
                        read += 1;
                        self.stage_ = StrStage::Body;
                    }
                    Some(_) => {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            read,
                            total_base + read,
                        ));
                    }
                },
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
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        self.decoder_.feed_(rx)
    }
}

impl<A: Allocator> TrDecoder<str> for StrDecoder<A> {
    type Error = JsonDecodeError;
    type Machine<'a>
        = StrDecodeMachine<'a, A>
    where
        Self: 'a;
    type Output = String<A>;

    fn machine(&mut self) -> Self::Machine<'_> {
        StrDecodeMachine { decoder_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}
