use alloc::{alloc::Global, vec::Vec};
use core::alloc::Allocator;

use abs_denco::de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder};
use abs_str::String;

use crate::{
    error_::{JsonDecodeError, JsonDecodeKind},
    format_::{DecodeFormat, StrScan},
};

/// `str` 的 owned JSON 解码器。
///
/// 解码器持有字节目标与最终字符串，不实现推进逻辑；字符串 token 的扫描/反转义
/// 由 format-layer 负责，阶段推进由 [`StrDecodeMachine`] 完成。
pub struct StrDecoder<A: Allocator = Global> {
    bytes_: Option<Vec<u8, A>>,
    value_: Option<String<A>>,
    format_: DecodeFormat,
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
            format_: DecodeFormat::new_(),
        }
    }
}

impl<A: Allocator + Default> Default for StrDecoder<A> {
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

/// [`StrDecoder`] 的 sans-io 状态机。
pub struct StrDecodeMachine<'a, A: Allocator = Global> {
    bytes_: &'a mut Option<Vec<u8, A>>,
    value_: &'a mut Option<String<A>>,
    format_: &'a mut DecodeFormat,
}

impl<A: Allocator> TrDecodeMachine for StrDecodeMachine<'_, A> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let outcome = {
            let Some(bytes) = self.bytes_.as_mut() else {
                return Err(JsonDecodeError::new_(
                    JsonDecodeKind::InvalidSyntax,
                    0,
                    0,
                ));
            };
            self.format_.read_str_into(rx, bytes, 0)
        };
        match outcome {
            Ok(StrScan::NeedMore { read, needed }) => {
                Ok(DecodeMachineStatus::Progress { read, needed })
            }
            Ok(StrScan::Done { read, sum }) => {
                let Some(bytes) = self.bytes_.take() else {
                    return Err(JsonDecodeError::new_(
                        JsonDecodeKind::InvalidSyntax,
                        read,
                        sum,
                    ));
                };
                match String::from_utf8_in(bytes) {
                    Ok(text) => {
                        *self.value_ = Some(text);
                        Ok(DecodeMachineStatus::Success { read, sum })
                    }
                    Err(_) => Err(JsonDecodeError::new_(
                        JsonDecodeKind::InvalidSyntax,
                        read,
                        sum,
                    )),
                }
            }
            Err(err) => Err(err),
        }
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
            bytes_: &mut self.bytes_,
            value_: &mut self.value_,
            format_: &mut self.format_,
        }
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.format_.done_() {
            self.value_.take().ok_or(self)
        } else {
            Err(self)
        }
    }
}
