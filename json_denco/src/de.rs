//! JSON 基础类型解码器。
//!
//! 每个类型有自己的解码状态机；容器只持有子状态机和游标，不把整个值解析完
//! 再返回。`u64` 遇到第一个非数字字节就 `Success`（不消费该字节），由父机器
//! 或调用方决定它是 `,`、`]` 还是非法分隔符。没有 `feed_eof`：帧边界由调用方
//! 负责。

use abs_denco::de::{
    DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder, TrDecodeMachine,
    TrDecoder,
};

use crate::error_::{JsonDecodeError, JsonDecodeKind};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// u64
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `u64` 的 JSON 解码器。
pub struct JsonU64Decoder {
    state_: JsonU64DecodeState,
}

impl JsonU64Decoder {
    /// 构造一个空的 `u64` 解码器。
    pub fn new() -> Self {
        JsonU64Decoder {
            state_: JsonU64DecodeState {
                value_: 0,
                consumed_: 0,
                done_: false,
            },
        }
    }
}

impl Default for JsonU64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonU64Decoder`] 持有的解码状态。
pub struct JsonU64DecodeState {
    value_: u64,
    consumed_: usize,
    done_: bool,
}

impl JsonU64DecodeState {
    fn value_(&self) -> u64 {
        self.value_
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
        let mut read = 0usize;
        loop {
            match rx.get(read) {
                Some(&byte) if byte.is_ascii_digit() => {
                    let digit = (byte - b'0') as u64;
                    let Some(next) = self
                        .value_
                        .checked_mul(10)
                        .and_then(|current| current.checked_add(digit))
                    else {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::NumberOverflow,
                            read,
                            self.consumed_ + read,
                        ));
                    };
                    self.value_ = next;
                    read += 1;
                }
                Some(_) => {
                    if self.consumed_ == 0 && read == 0 {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            0,
                            0,
                        ));
                    }
                    // 不消费这个字节；调用方决定它是不是合法分隔符。
                    self.consumed_ += read;
                    self.done_ = true;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.consumed_,
                    });
                }
                None => {
                    if self.consumed_ == 0 && read == 0 {
                        return Ok(DecodeMachineStatus::Progress { read: 0, needed: 1 });
                    }
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                }
            }
        }
    }
}

impl TrDecodeMachine for &mut JsonU64DecodeState {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<u64> for JsonU64Decoder {
    type Error = JsonDecodeError;
    type Machine<'a> = &'a mut JsonU64DecodeState where Self: 'a;
    type Output = u64;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            Ok(self.state_.value_())
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// str（owned）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `str` 的 owned JSON 解码器。
pub struct JsonStrDecoder {
    state_: JsonStrDecodeState,
}

impl JsonStrDecoder {
    /// 构造一个空的字符串解码器。
    pub fn new() -> Self {
        JsonStrDecoder {
            state_: JsonStrDecodeState {
                value_: String::new(),
                stage_: StrStage::Open,
                total_: 0,
                done_: false,
            },
        }
    }
}

impl Default for JsonStrDecoder {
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
pub struct JsonStrDecodeState {
    value_: String,
    stage_: StrStage,
    total_: usize,
    done_: bool,
}

impl JsonStrDecodeState {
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

impl TrDecodeMachine for &mut JsonStrDecodeState {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<str> for JsonStrDecoder {
    type Error = JsonDecodeError;
    type Machine<'a> = &'a mut JsonStrDecodeState where Self: 'a;
    type Output = String;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            Ok(core::mem::take(&mut self.state_.value_))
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
pub struct JsonBorrowingStrDecoder<'buf> {
    state_: JsonBorrowingStrDecodeState<'buf>,
}

impl<'buf> JsonBorrowingStrDecoder<'buf> {
    /// 构造一个空的零拷贝字符串解码器。
    pub fn new() -> Self {
        JsonBorrowingStrDecoder {
            state_: JsonBorrowingStrDecodeState {
                value_: None,
                done_: false,
            },
        }
    }
}

impl<'buf> Default for JsonBorrowingStrDecoder<'buf> {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonBorrowingStrDecoder`] 持有的解码状态。
pub struct JsonBorrowingStrDecodeState<'buf> {
    value_: Option<&'buf str>,
    done_: bool,
}

impl<'buf> JsonBorrowingStrDecodeState<'buf> {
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

impl<'buf> TrBorrowingDecodeMachine<'buf> for &mut JsonBorrowingStrDecodeState<'buf> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl<'buf> TrBorrowingDecoder<'buf, str> for JsonBorrowingStrDecoder<'buf> {
    type Error = JsonDecodeError;
    type Machine<'a> = &'a mut JsonBorrowingStrDecodeState<'buf> where Self: 'a;
    type Output = &'buf str;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            self.state_.value_.take().ok_or(self)
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 数组公共阶段
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayStage {
    Open,
    FirstOrEnd,
    Element,
    CommaOrEnd,
    Done,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u8]
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `[u8]` 的 JSON 数字数组解码器。
pub struct JsonBytesDecoder {
    state_: JsonBytesDecodeState,
}

impl JsonBytesDecoder {
    /// 构造一个空的字节数组解码器。
    pub fn new() -> Self {
        JsonBytesDecoder {
            state_: JsonBytesDecodeState {
                values_: Vec::new(),
                index_: 0,
                stage_: ArrayStage::Open,
                child_: None,
                total_: 0,
                element_start_: 0,
                done_: false,
            },
        }
    }
}

impl Default for JsonBytesDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonBytesDecoder`] 持有的解码状态。
pub struct JsonBytesDecodeState {
    values_: Vec<u8>,
    index_: usize,
    stage_: ArrayStage,
    child_: Option<JsonU64DecodeState>,
    total_: usize,
    element_start_: usize,
    done_: bool,
}

impl JsonBytesDecodeState {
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
                        self.element_start_ = read;
                        self.child_ = Some(JsonU64DecodeState {
                            value_: 0,
                            consumed_: 0,
                            done_: false,
                        });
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
                                    return Err(JsonDecodeError::new_(
                                        JsonDecodeKind::NumberOverflow,
                                        self.element_start_,
                                        total_base + self.element_start_,
                                    ));
                                }
                            };
                            self.values_.push(byte);
                            self.index_ += 1;
                            self.stage_ = ArrayStage::CommaOrEnd;
                        }
                        Err(err) => {
                            return Err(err.shift_(read, total_base + read));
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

impl TrDecodeMachine for &mut JsonBytesDecodeState {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<[u8]> for JsonBytesDecoder {
    type Error = JsonDecodeError;
    type Machine<'a> = &'a mut JsonBytesDecodeState where Self: 'a;
    type Output = Vec<u8>;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            Ok(core::mem::take(&mut self.state_.values_))
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u64]
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `[u64]` 的 JSON 数组解码器。
pub struct JsonVecU64Decoder {
    state_: JsonVecU64DecodeState,
}

impl JsonVecU64Decoder {
    /// 构造一个空的 `u64` 数组解码器。
    pub fn new() -> Self {
        JsonVecU64Decoder {
            state_: JsonVecU64DecodeState {
                values_: Vec::new(),
                index_: 0,
                stage_: ArrayStage::Open,
                child_: None,
                total_: 0,
                done_: false,
            },
        }
    }
}

impl Default for JsonVecU64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonVecU64Decoder`] 持有的解码状态。
pub struct JsonVecU64DecodeState {
    values_: Vec<u64>,
    index_: usize,
    stage_: ArrayStage,
    child_: Option<JsonU64DecodeState>,
    total_: usize,
    done_: bool,
}

impl JsonVecU64DecodeState {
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
                        self.child_ = Some(JsonU64DecodeState {
                            value_: 0,
                            consumed_: 0,
                            done_: false,
                        });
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
                            self.values_.push(value);
                            self.index_ += 1;
                            self.stage_ = ArrayStage::CommaOrEnd;
                        }
                        Err(err) => {
                            return Err(err.shift_(read, total_base + read));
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

impl TrDecodeMachine for &mut JsonVecU64DecodeState {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<[u64]> for JsonVecU64Decoder {
    type Error = JsonDecodeError;
    type Machine<'a> = &'a mut JsonVecU64DecodeState where Self: 'a;
    type Output = Vec<u64>;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            Ok(core::mem::take(&mut self.state_.values_))
        } else {
            Err(self)
        }
    }
}
