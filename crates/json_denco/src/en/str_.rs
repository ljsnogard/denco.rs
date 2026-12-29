use alloc::borrow::Cow;

use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::{error_::JsonEncodeError, format_::EncodeFormat};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Open,
    Body,
    Close,
    Done,
}

/// `str` JSON 编码的持久状态。
struct StrEncodeState<'v> {
    /// 待编码的 UTF-8 字节：可以是借用的 `&'v str`，也可以是适配器合成的
    /// owned 字符串（跨 `feed` 持有到写入完成）。
    value_: Cow<'v, [u8]>,
    pos_: usize,
    stage_: StrStage,
    total_: usize,
}

/// `str` 的 JSON 编码器。
///
/// 编码器只保存输入值引用、编码状态与 JSON format 状态；推进由
/// [`StrEncodeMachine`] 完成。字符串的引号/转义由 format-layer 负责。
pub struct StrEncoder<'v> {
    state_: StrEncodeState<'v>,
    format_: EncodeFormat,
}

impl<'v> StrEncoder<'v> {
    /// 构造一个字符串编码器。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::en::{TrEncodeMachine, TrEncoder};
    /// use json_denco::en::StrEncoder;
    ///
    /// let mut encoder = StrEncoder::new("hi");
    /// let mut out = [0u8; 8usize];
    /// let mut machine = encoder.machine();
    /// let status = machine.feed(&mut out).unwrap();
    /// assert_eq!(status.written_count(), 4usize);
    /// assert_eq!(&out[..4usize], b"\"hi\"");
    /// ```
    pub fn new(value: &'v str) -> Self {
        StrEncoder {
            state_: StrEncodeState {
                value_: Cow::Borrowed(value.as_bytes()),
                pos_: 0,
                stage_: StrStage::Open,
                total_: 0,
            },
            format_: EncodeFormat::new_(),
        }
    }

    /// 用 owned 字符串构造编码器（消息层 `OwnedString` 动作用）。
    ///
    /// owned 数据保存在编码器状态里，因此可以跨 `feed` 持有到写入完成；
    /// `OwnedString` 编码动作（`DisplayFromStr` 等适配器合成）走此入口。
    pub(crate) fn new_owned(value: alloc::string::String) -> Self {
        StrEncoder {
            state_: StrEncodeState {
                value_: Cow::Owned(value.into_bytes()),
                pos_: 0,
                stage_: StrStage::Open,
                total_: 0,
            },
            format_: EncodeFormat::new_(),
        }
    }
}

/// [`StrEncoder`] 的 sans-io 状态机。
///
/// 状态机借用编码器的输入状态与 format 状态；token 语法在 format-layer，
/// 阶段推进在这里。
pub struct StrEncodeMachine<'a, 'v> {
    state_: &'a mut StrEncodeState<'v>,
    format_: &'a mut EncodeFormat,
}

impl TrEncodeMachine for StrEncodeMachine<'_, '_> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let format = &mut *self.format_;
        let total_base = state.total_;
        let mut written = 0usize;
        loop {
            match state.stage_ {
                StrStage::Open => {
                    let w = format.write_open(&mut tx[written..]);
                    if w == 0 {
                        break;
                    }
                    written += w;
                    state.stage_ = StrStage::Body;
                }
                StrStage::Body => {
                    let (consumed, w) =
                        match format.write_body(&state.value_[state.pos_..], &mut tx[written..]) {
                            Ok(outcome) => outcome,
                            Err(err) => {
                                let written_err = written + err.written_;
                                return Err(JsonEncodeError::new_(
                                    err.kind_,
                                    written_err,
                                    total_base + written_err,
                                ));
                            }
                        };
                    written += w;
                    state.pos_ += consumed;
                    if written == tx.len() {
                        // 窗口已满：待写转义留在 format 的 pending 里，下次先冲刷。
                        break;
                    }
                    if consumed == 0usize && w == 0usize {
                        // 输入与 pending 都写完了才会 `(0, 0)`；此时才允许进入
                        // `Close`，否则窗口末尾的 pending 转义会被丢掉。
                        if state.pos_ == state.value_.len() {
                            state.stage_ = StrStage::Close;
                        } else {
                            // Body 有空间时一定会消费输入，这里只是防御死循环。
                            break;
                        }
                    }
                }
                StrStage::Close => {
                    let w = format.write_close(&mut tx[written..]);
                    if w == 0 {
                        break;
                    }
                    written += w;
                    state.stage_ = StrStage::Done;
                }
                StrStage::Done => {
                    state.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: state.total_,
                    });
                }
            }
        }
        state.total_ += written;
        let needed = match state.stage_ {
            StrStage::Open => 1,
            // 转义会放大输出，剩余输入量不是可靠的上界；0 表示不确定。
            StrStage::Body => 0,
            StrStage::Close => 1,
            StrStage::Done => 0,
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl<'v> TrEncoder<str> for StrEncoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a>
        = StrEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        StrEncodeMachine {
            state_: &mut self.state_,
            format_: &mut self.format_,
        }
    }
}
