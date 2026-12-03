use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::{error_::MpEncodeError, format_::EncodeFormat};

/// `[u8]` MessagePack `bin` 编码的持久状态。
struct BytesEncodeState<'v> {
    value_: &'v [u8],
    body_pos_: usize,
    total_: usize,
}

/// `[u8]` 的 MessagePack `bin` 编码器。
///
/// 编码器只保存值引用、body 游标与 format 状态；长度头/body 的 token 语义由
/// format-layer 负责，推进由 [`BytesEncodeMachine`] 完成。
pub struct BytesEncoder<'v> {
    state_: BytesEncodeState<'v>,
    format_: EncodeFormat,
}

impl<'v> BytesEncoder<'v> {
    /// 构造一个 `bin` 编码器。
    pub fn new(value: &'v [u8]) -> Self {
        let mut format = EncodeFormat::new_();
        let _ = format.begin_bin(value.len());
        BytesEncoder {
            state_: BytesEncodeState {
                value_: value,
                body_pos_: 0,
                total_: 0,
            },
            format_: format,
        }
    }
}

/// [`BytesEncoder`] 的 sans-io 状态机。
pub struct BytesEncodeMachine<'a, 'v> {
    state_: &'a mut BytesEncodeState<'v>,
    format_: &'a mut EncodeFormat,
}

impl TrEncodeMachine for BytesEncodeMachine<'_, '_> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let state = &mut *self.state_;
        let format = &mut *self.format_;
        if let Some(kind) = format.bin_error_() {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let mut written = 0usize;
        loop {
            if !format.bin_header_done_() {
                written += format.write_bin_header(&mut tx[written..]);
                if !format.bin_header_done_() {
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
        let needed = if format.bin_header_done_() {
            state.value_.len() - state.body_pos_
        } else {
            format.bin_header_needed_()
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl<'v> TrEncoder<[u8]> for BytesEncoder<'v> {
    type Error = MpEncodeError;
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
