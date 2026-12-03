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

/// `str` JSON 解码的持久状态。
struct StrDecodeState {
    stage_: StrStage,
    total_: usize,
    done_: bool,
}

/// `str` 的 owned JSON 解码器。
///
/// 解码器持有目标字符串与解码状态，不实现推进逻辑；推进由
/// [`StrDecodeMachine`] 完成。分配器按 `&'alloc Arena` / `Arena` / `Global`
/// 三级选择；默认是 `Global`。
///
/// 当前实现只接受 ASCII 正文，其它字节按非法语法处理；完整 UTF-8 与 `\uXXXX`
/// 转义留待后续按格式细节补齐。
pub struct StrDecoder<A: Allocator = Global> {
    value_: String<A>,
    state_: StrDecodeState,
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
            state_: StrDecodeState {
                stage_: StrStage::Open,
                total_: 0,
                done_: false,
            },
        }
    }
}

impl<A: Allocator + Default> Default for StrDecoder<A> {
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

/// [`StrDecoder`] 的 sans-io 状态机。
///
/// 状态机借用解码器的目标字符串与状态，所有阶段推进都在这里完成。
pub struct StrDecodeMachine<'a, A: Allocator = Global> {
    value_: &'a mut String<A>,
    state_: &'a mut StrDecodeState,
}

impl<A: Allocator> TrDecodeMachine for StrDecodeMachine<'_, A> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let value = &mut *self.value_;
        let state = &mut *self.state_;
        let total_base = state.total_;
        let mut read = 0usize;
        loop {
            match state.stage_ {
                StrStage::Open => match rx.get(read) {
                    Some(&b'"') => {
                        read += 1;
                        state.stage_ = StrStage::Body;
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
                        state.stage_ = StrStage::Done;
                        state.total_ += read;
                        state.done_ = true;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: state.total_,
                        });
                    }
                    Some(&b'\\') => {
                        read += 1;
                        state.stage_ = StrStage::Escape;
                    }
                    Some(&byte) if byte < 0x20 => {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            read,
                            total_base + read,
                        ));
                    }
                    Some(&byte) if byte.is_ascii() => {
                        value.push(byte as char);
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
                        value.push('"');
                        read += 1;
                        state.stage_ = StrStage::Body;
                    }
                    Some(&b'\\') => {
                        value.push('\\');
                        read += 1;
                        state.stage_ = StrStage::Body;
                    }
                    Some(&b'n') => {
                        value.push('\n');
                        read += 1;
                        state.stage_ = StrStage::Body;
                    }
                    Some(&b't') => {
                        value.push('\t');
                        read += 1;
                        state.stage_ = StrStage::Body;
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
                    state.total_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: state.total_,
                    });
                }
            }
        }
        state.total_ += read;
        let needed = match state.stage_ {
            StrStage::Open | StrStage::Escape => 1,
            // JSON 字符串没有长度前缀，正文剩余量未知；用 0 让驱动借尽可能
            // 大的窗口，而不是逐字节轮询。
            StrStage::Body => 0,
            StrStage::Done => 0,
        };
        Ok(DecodeMachineStatus::Progress { read, needed })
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
        StrDecodeMachine {
            value_: &mut self.value_,
            state_: &mut self.state_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}
