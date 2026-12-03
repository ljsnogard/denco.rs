use abs_denco::de::{
    DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder, TrDecodeMachine,
    TrDecoder,
};

use crate::error_::{JsonDecodeError, JsonDecodeKind};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// str（owned）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `str` 的 owned JSON 解码器。
pub struct StrDecoder {
    machine_: StrDecodeMachine,
}

impl StrDecoder {
    /// 构造一个空的字符串解码器。
    pub fn new() -> Self {
        StrDecoder {
            machine_: StrDecodeMachine {
                value_: String::new(),
                stage_: StrStage::Open,
                total_: 0,
                done_: false,
            },
        }
    }
}

impl Default for StrDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Open,
    Body,
    Escape,
    Done,
}

/// [`JsonStrDecoder`] 持有的解码状态。
///
/// 输出 `String` 属于 decoder；状态机只把 chunk 追加进去，不额外复制。
pub struct StrDecodeMachine {
    value_: String,
    stage_: StrStage,
    total_: usize,
    done_: bool,
}

impl StrDecodeMachine {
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

impl TrDecodeMachine for &mut StrDecodeMachine {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<str> for StrDecoder {
    type Error = JsonDecodeError;
    type Machine<'a> = &'a mut StrDecodeMachine where Self: 'a;
    type Output = String;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.machine_
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.machine_.done_ {
            Ok(core::mem::take(&mut self.machine_.value_))
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// str（零拷贝）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `str` 的零拷贝 JSON 解码器。
///
/// 策略与 owned 版本不同：要求整条字符串在一次 `feed` 的稳定切片里出现，
/// 这样输出可以直接借用输入。跨段字符串请用 [`JsonStrDecoder`]。
pub struct BorrowingStrDecoder<'buf> {
    machine_: BorrowingStrDecodeMachine<'buf>,
}

impl<'buf> BorrowingStrDecoder<'buf> {
    /// 构造一个空的零拷贝字符串解码器。
    pub fn new() -> Self {
        BorrowingStrDecoder {
            machine_: BorrowingStrDecodeMachine {
                value_: None,
                done_: false,
            },
        }
    }
}

impl<'buf> Default for BorrowingStrDecoder<'buf> {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonBorrowingStrDecoder`] 持有的解码状态。
pub struct BorrowingStrDecodeMachine<'buf> {
    value_: Option<&'buf str>,
    done_: bool,
}

impl<'buf> BorrowingStrDecodeMachine<'buf> {
    fn feed_(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
        let mut index = 0usize;
        if rx.first() != Some(&b'"') {
            return Err(JsonDecodeError::new_(
                JsonDecodeKind::InvalidSyntax,
                0,
                0,
            ));
        }
        index += 1;
        let start = index;
        loop {
            match rx.get(index) {
                None => {
                    return Err(JsonDecodeError::new_(
                        JsonDecodeKind::UnexpectedEof,
                        rx.len(),
                        rx.len(),
                    ));
                }
                Some(&b'"') => {
                    let text = core::str::from_utf8(&rx[start..index]).map_err(|_| {
                        JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, index, index)
                    })?;
                    self.value_ = Some(text);
                    self.done_ = true;
                    return Ok(DecodeMachineStatus::Success {
                        read: index + 1,
                        sum: index + 1,
                    });
                }
                Some(&b'\\') => {
                    return Err(JsonDecodeError::new_(
                        JsonDecodeKind::UnsupportedEscape,
                        index,
                        index,
                    ));
                }
                Some(&byte) if byte < 0x20 => {
                    return Err(JsonDecodeError::new_(
                        JsonDecodeKind::InvalidSyntax,
                        index,
                        index,
                    ));
                }
                Some(_) => index += 1,
            }
        }
    }
}

impl<'buf> TrBorrowingDecodeMachine<'buf> for &mut BorrowingStrDecodeMachine<'buf> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl<'buf> TrBorrowingDecoder<'buf, str> for BorrowingStrDecoder<'buf> {
    type Error = JsonDecodeError;
    type Machine<'a> = &'a mut BorrowingStrDecodeMachine<'buf> where Self: 'a;
    type Output = &'buf str;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.machine_
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.machine_.done_ {
            self.machine_.value_.take().ok_or(self)
        } else {
            Err(self)
        }
    }
}
