use alloc::{borrow::Cow, vec::Vec};

use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use super::{array_prefix_::ArrayStage, u64_::U64Encoder};
use crate::{error_::JsonEncodeError, format_::EncodeFormat};

/// `[u8]` JSON 数组编码的持久状态。
struct BytesEncodeState<'v> {
    /// 待编码的字节：可以是借用的 `&'v [u8]`，也可以是适配器合成的 owned
    /// 字节串（跨 `feed` 持有到写入完成）。
    values_: Cow<'v, [u8]>,
    index_: usize,
    stage_: ArrayStage,
    child_: Option<U64Encoder>,
    total_: usize,
}

/// `[u8]` 的 JSON 编码器。
///
/// JSON 没有二进制类型，因此按数字数组编码，例如 `[1,2,3]`。编码器只保存输入
/// 引用与状态；推进由 [`BytesEncodeMachine`] 完成。
pub struct BytesEncoder<'v> {
    state_: BytesEncodeState<'v>,
    format_: EncodeFormat,
}

impl<'v> BytesEncoder<'v> {
    /// 构造一个字节数组编码器。
    pub fn new(value: &'v [u8]) -> Self {
        BytesEncoder {
            state_: BytesEncodeState {
                values_: Cow::Borrowed(value),
                index_: 0,
                stage_: ArrayStage::Open,
                child_: None,
                total_: 0,
            },
            format_: EncodeFormat::new_(),
        }
    }

    /// 用 owned 字节串构造编码器（消息层 `OwnedBytes` 动作用）。
    ///
    /// owned 数据保存在编码器状态里，因此可以跨 `feed` 持有到写入完成；
    /// `OwnedBytes` 编码动作（`FromInto` / `Hex` 等适配器合成）走此入口。
    pub(crate) fn new_owned(value: Vec<u8>) -> Self {
        BytesEncoder {
            state_: BytesEncodeState {
                values_: Cow::Owned(value),
                index_: 0,
                stage_: ArrayStage::Open,
                child_: None,
                total_: 0,
            },
            format_: EncodeFormat::new_(),
        }
    }
}

/// [`BytesEncoder`] 的 sans-io 状态机。
pub struct BytesEncodeMachine<'a, 'v> {
    state_: &'a mut BytesEncodeState<'v>,
    format_: &'a mut EncodeFormat,
}

impl TrEncodeMachine for BytesEncodeMachine<'_, '_> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let format = &mut *self.format_;
        let mut written = 0usize;
        loop {
            match state.stage_ {
                ArrayStage::Open => {
                    let w = format.write_array_open(&mut tx[written..]);
                    if w == 0 {
                        break;
                    }
                    written += w;
                    state.stage_ = if state.values_.is_empty() {
                        ArrayStage::Close
                    } else {
                        ArrayStage::Element
                    };
                }
                ArrayStage::Comma => {
                    let w = format.write_comma(&mut tx[written..]);
                    if w == 0 {
                        break;
                    }
                    written += w;
                    state.stage_ = ArrayStage::Element;
                }
                ArrayStage::Close => {
                    let w = format.write_array_close(&mut tx[written..]);
                    if w == 0 {
                        break;
                    }
                    written += w;
                    state.stage_ = ArrayStage::Done;
                }
                ArrayStage::Element => {
                    if state.child_.is_none() {
                        let value = state.values_[state.index_] as u64;
                        state.child_ = Some(U64Encoder::new(value));
                    }
                    let outcome = match state.child_.as_mut() {
                        Some(child) => {
                            let mut machine = child.machine();
                            machine.feed(&mut tx[written..])
                        }
                        None => break,
                    };
                    match outcome {
                        Ok(EncodeMachineStatus::Progress {
                            written: w,
                            needed: _,
                        }) => {
                            written += w;
                            break;
                        }
                        Ok(EncodeMachineStatus::Success { written: w, sum: _ }) => {
                            written += w;
                            state.index_ += 1;
                            state.child_ = None;
                            state.stage_ = if state.index_ == state.values_.len() {
                                ArrayStage::Close
                            } else {
                                ArrayStage::Comma
                            };
                        }
                        Err(err) => {
                            return Err(err.rebase_(written, state.total_ + written));
                        }
                    }
                }
                ArrayStage::Done => {
                    state.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: state.total_,
                    });
                }
            }
        }
        state.total_ += written;
        // 元素正文长度由子 u64 编码器决定；父机器不知道确切剩余量，用 0
        // 表示「不确定」，让异步驱动可以一次借出尽可能大的窗口。
        let needed = match state.stage_ {
            ArrayStage::Open | ArrayStage::Comma | ArrayStage::Close => 1,
            ArrayStage::Element | ArrayStage::Done => 0,
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl<'v> TrEncoder<[u8]> for BytesEncoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a>
        = BytesEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        BytesEncodeMachine {
            state_: &mut self.state_,
            format_: &mut self.format_,
        }
    }
}
