use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::{error_::MpEncodeError, format_::EncodeFormat};

/// `str` MessagePack 编码的持久状态。
struct StrEncodeState<'v> {
    value_: &'v [u8],
    body_pos_: usize,
    total_: usize,
}

/// `str` 的 MessagePack 编码器。
///
/// 编码器只保存输入引用、body 游标与 format 状态；长度头/body 的 token 语义
/// 由 format-layer 负责，推进由 [`StrEncodeMachine`] 完成。
pub struct StrEncoder<'v> {
    state_: StrEncodeState<'v>,
    format_: EncodeFormat,
}

impl<'v> StrEncoder<'v> {
    /// 构造一个字符串编码器。
    pub fn new(value: &'v str) -> Self {
        let value = value.as_bytes();
        let mut format = EncodeFormat::new_();
        let _ = format.begin_str(value.len());
        StrEncoder {
            state_: StrEncodeState {
                value_: value,
                body_pos_: 0,
                total_: 0,
            },
            format_: format,
        }
    }
}

/// [`StrEncoder`] 的 sans-io 状态机。
pub struct StrEncodeMachine<'a, 'v> {
    state_: &'a mut StrEncodeState<'v>,
    format_: &'a mut EncodeFormat,
}

impl TrEncodeMachine for StrEncodeMachine<'_, '_> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let format = &mut *self.format_;
        if let Some(kind) = format.error_() {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let mut written = 0usize;
        loop {
            if !format.header_done_() {
                written += format.write_header(&mut tx[written..]);
                if !format.header_done_() {
                    break;
                }
                continue;
            }
            let remaining = state.value_.len() - state.body_pos_;
            if remaining == 0 {
                state.total_ += written;
                return Ok(EncodeMachineStatus::Success {
                    written,
                    sum: state.total_,
                });
            }
            if written == tx.len() {
                break;
            }
            let take = core::cmp::min(remaining, tx.len() - written);
            tx[written..written + take]
                .copy_from_slice(&state.value_[state.body_pos_..state.body_pos_ + take]);
            written += take;
            state.body_pos_ += take;
        }
        state.total_ += written;
        let needed = if format.header_done_() {
            state.value_.len() - state.body_pos_
        } else {
            format.header_needed_()
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl<'v> TrEncoder<str> for StrEncoder<'v> {
    type Error = MpEncodeError;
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
