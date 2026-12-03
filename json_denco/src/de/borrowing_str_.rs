use abs_denco::de::{DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder};

use crate::{error_::JsonDecodeError, format_::DecodeFormat};

/// `str` 的零拷贝 JSON 解码器。
///
/// 使用 format-layer 的 span 路径：要求整条无转义字符串在一次 `feed` 的稳定
/// 切片里出现，输出直接借用输入。有转义或跨段时请用 owned 的
/// [`StrDecoder`](super::StrDecoder)。
pub struct BorrowingStrDecoder<'buf> {
    value_: Option<&'buf str>,
    done_: bool,
    format_: DecodeFormat,
}

impl<'buf> BorrowingStrDecoder<'buf> {
    /// 构造一个空的零拷贝字符串解码器。
    pub fn new() -> Self {
        BorrowingStrDecoder {
            value_: None,
            done_: false,
            format_: DecodeFormat::new_(),
        }
    }
}

impl Default for BorrowingStrDecoder<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// [`BorrowingStrDecoder`] 的 sans-io 状态机。
pub struct BorrowingStrDecodeMachine<'a, 'buf> {
    decoder_: &'a mut BorrowingStrDecoder<'buf>,
}

impl<'buf> TrBorrowingDecodeMachine<'buf> for BorrowingStrDecodeMachine<'_, 'buf> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (text, read) = self.decoder_.format_.read_str_span(rx, 0)?;
        self.decoder_.value_ = Some(text);
        self.decoder_.done_ = true;
        Ok(DecodeMachineStatus::Success {
            read,
            sum: read,
        })
    }
}

impl<'buf> TrBorrowingDecoder<'buf, str> for BorrowingStrDecoder<'buf> {
    type Error = JsonDecodeError;
    type Machine<'a>
        = BorrowingStrDecodeMachine<'a, 'buf>
    where
        Self: 'a;
    type Output = &'buf str;

    fn machine(&mut self) -> Self::Machine<'_> {
        BorrowingStrDecodeMachine { decoder_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            self.value_.ok_or(self)
        } else {
            Err(self)
        }
    }
}
