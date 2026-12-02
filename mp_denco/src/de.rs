//! MessagePack 基础类型解码器。
//!
//! 每个类型有自己的状态机；`u64` 按 tag/payload 增量读，`str`/`bin` 把 body 直接
//! 追加到 decoder 自己的存储，`array` 父状态持有子 `u64` 状态并反复 `feed`。
//! 长度前缀决定值边界；没有 `feed_eof`。

use abs_denco::de::{
    DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder, TrDecodeMachine,
    TrDecoder,
};

use crate::{
    error_::{MpDecodeError, MpDecodeKind},
    tag_::{
        BITS_PER_BYTE, FIXARRAY_LEN_MASK, FIXINT_MAX, FIXSTR_LEN_MASK,
        TAG_ARRAY16, TAG_ARRAY32, TAG_BIN16, TAG_BIN32, TAG_BIN8,
        TAG_FIXARRAY_MAX, TAG_FIXARRAY_MIN, TAG_FIXSTR_MAX, TAG_FIXSTR_MIN, TAG_LEN,
        TAG_STR16, TAG_STR32, TAG_STR8, TAG_UINT16, TAG_UINT32, TAG_UINT64, TAG_UINT8,
        WIDTH_1, WIDTH_2, WIDTH_4, WIDTH_8,
    },
};

fn invalid_tag_(read: usize) -> MpDecodeError {
    MpDecodeError::new_(MpDecodeKind::InvalidTag, read, read)
}

fn take_(rx: &[u8], index: usize, count: usize) -> Result<usize, MpDecodeError> {
    let end = index
        .checked_add(count)
        .ok_or_else(|| MpDecodeError::new_(MpDecodeKind::LengthOverflow, index, index))?;
    if end > rx.len() {
        return Err(MpDecodeError::new_(
            MpDecodeKind::UnexpectedEof,
            rx.len(),
            rx.len(),
        ));
    }
    Ok(end)
}

fn read_u8_(rx: &[u8], index: usize) -> Result<(usize, u8), MpDecodeError> {
    let end = take_(rx, index, 1)?;
    Ok((end, rx[index]))
}

fn read_u16_(rx: &[u8], index: usize) -> Result<(usize, u16), MpDecodeError> {
    let end = take_(rx, index, 2)?;
    let mut bytes = [0u8; 2];
    bytes.copy_from_slice(&rx[index..end]);
    Ok((end, u16::from_be_bytes(bytes)))
}

fn read_u32_(rx: &[u8], index: usize) -> Result<(usize, u32), MpDecodeError> {
    let end = take_(rx, index, 4)?;
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&rx[index..end]);
    Ok((end, u32::from_be_bytes(bytes)))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// u64
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum U64Stage {
    Tag,
    Payload { width_: u8, pos_: u8 },
    Done,
}

/// `u64` 的 MessagePack 解码器。
pub struct MpU64Decoder {
    state_: MpU64DecodeState,
}

impl MpU64Decoder {
    /// 构造一个空的 `u64` 解码器。
    pub fn new() -> Self {
        MpU64Decoder {
            state_: MpU64DecodeState {
                value_: 0,
                stage_: U64Stage::Tag,
                consumed_: 0,
            },
        }
    }
}

impl Default for MpU64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MpU64Decoder`] 持有的解码状态。
pub struct MpU64DecodeState {
    value_: u64,
    stage_: U64Stage,
    consumed_: usize,
}

impl MpU64DecodeState {
    fn value_(&self) -> u64 {
        self.value_
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                U64Stage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    match tag {
                        tag if tag <= FIXINT_MAX => {
                            self.value_ = tag as u64;
                            read += TAG_LEN as usize;
                            self.consumed_ += read;
                            self.stage_ = U64Stage::Done;
                            return Ok(DecodeMachineStatus::Success {
                                read,
                                sum: self.consumed_,
                            });
                        }
                        TAG_UINT8 => {
                            read += TAG_LEN as usize;
                            self.stage_ = U64Stage::Payload {
                                width_: WIDTH_1,
                                pos_: 0,
                            };
                        }
                        TAG_UINT16 => {
                            read += TAG_LEN as usize;
                            self.stage_ = U64Stage::Payload {
                                width_: WIDTH_2,
                                pos_: 0,
                            };
                        }
                        TAG_UINT32 => {
                            read += TAG_LEN as usize;
                            self.stage_ = U64Stage::Payload {
                                width_: WIDTH_4,
                                pos_: 0,
                            };
                        }
                        TAG_UINT64 => {
                            read += TAG_LEN as usize;
                            self.stage_ = U64Stage::Payload {
                                width_: WIDTH_8,
                                pos_: 0,
                            };
                        }
                        _ => {
                            return Err(invalid_tag_(read));
                        }
                    }
                }
                U64Stage::Payload { width_, pos_ } => {
                    let mut pos = pos_;
                    while pos < width_ {
                        let Some(&byte) = rx.get(read) else { break };
                        self.value_ = (self.value_ << BITS_PER_BYTE) | byte as u64;
                        pos += 1;
                        read += TAG_LEN as usize;
                    }
                    if pos == width_ {
                        self.consumed_ += read;
                        self.stage_ = U64Stage::Done;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.consumed_,
                        });
                    }
                    self.stage_ = U64Stage::Payload { width_, pos_: pos };
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Progress {
                        read,
                        needed: (width_ - pos) as usize,
                    });
                }
                U64Stage::Done => {
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.consumed_,
                    });
                }
            }
        }
        self.consumed_ += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 1 })
    }
}

impl TrDecodeMachine for &mut MpU64DecodeState {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<u64> for MpU64Decoder {
    type Error = MpDecodeError;
    type Machine<'a> = &'a mut MpU64DecodeState where Self: 'a;
    type Output = u64;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.stage_ == U64Stage::Done {
            Ok(self.state_.value_())
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 长度头
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LenBytes {
    One,
    Two,
    Four,
}

impl LenBytes {
    fn count_(self) -> u8 {
        match self {
            Self::One => WIDTH_1,
            Self::Two => WIDTH_2,
            Self::Four => WIDTH_4,
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// str（owned）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Body,
    Done,
}

/// `str` 的 owned MessagePack 解码器。
pub struct MpStrDecoder {
    state_: MpStrDecodeState,
}

impl MpStrDecoder {
    /// 构造一个空的字符串解码器。
    pub fn new() -> Self {
        MpStrDecoder {
            state_: MpStrDecodeState {
                bytes_: Vec::new(),
                stage_: StrStage::Tag,
                len_: 0,
                remaining_: 0,
                consumed_: 0,
                string_start_: 0,
                done_: false,
            },
        }
    }
}

impl Default for MpStrDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MpStrDecoder`] 持有的解码状态。
///
/// body 直接追加到 decoder 的 `bytes_`，状态机不另外攒一份。
pub struct MpStrDecodeState {
    bytes_: Vec<u8>,
    stage_: StrStage,
    len_: u32,
    remaining_: usize,
    consumed_: usize,
    string_start_: usize,
    done_: bool,
}

impl MpStrDecodeState {
    fn finish_body_(&mut self, read: usize) -> Result<DecodeMachineStatus, MpDecodeError> {
        match core::str::from_utf8(&self.bytes_) {
            Ok(_) => {
                self.done_ = true;
                self.stage_ = StrStage::Done;
                self.consumed_ += read;
                Ok(DecodeMachineStatus::Success {
                    read,
                    sum: self.consumed_,
                })
            }
            Err(err) => {
                let invalid_abs = self.string_start_ + err.valid_up_to();
                let read_err = invalid_abs.saturating_sub(self.consumed_);
                Err(MpDecodeError::new_(
                    MpDecodeKind::InvalidUtf8,
                    read_err,
                    invalid_abs,
                ))
            }
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                StrStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_FIXSTR_MIN..=TAG_FIXSTR_MAX => {
                            self.len_ = (tag & FIXSTR_LEN_MASK) as u32;
                            self.remaining_ = self.len_ as usize;
                            self.string_start_ = self.consumed_ + read;
                            self.stage_ = StrStage::Body;
                            if self.remaining_ == 0 {
                                return self.finish_body_(read);
                            }
                        }
                        TAG_STR8 => {
                            self.stage_ = StrStage::Header {
                                kind_: LenBytes::One,
                                pos_: 0,
                            };
                        }
                        TAG_STR16 => {
                            self.stage_ = StrStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_STR32 => {
                            self.stage_ = StrStage::Header {
                                kind_: LenBytes::Four,
                                pos_: 0,
                            };
                        }
                        _ => return Err(invalid_tag_(read - TAG_LEN as usize)),
                    }
                }
                StrStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        self.len_ = (self.len_ << BITS_PER_BYTE) | byte as u32;
                        read += TAG_LEN as usize;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        self.remaining_ = self.len_ as usize;
                        self.string_start_ = self.consumed_ + read;
                        self.stage_ = StrStage::Body;
                        if self.remaining_ == 0 {
                            return self.finish_body_(read);
                        }
                    } else {
                        self.stage_ = StrStage::Header { kind_, pos_: pos };
                        self.consumed_ += read;
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    }
                }
                StrStage::Body => {
                    let take = core::cmp::min(self.remaining_, rx.len() - read);
                    self.bytes_.extend_from_slice(&rx[read..read + take]);
                    self.remaining_ -= take;
                    read += take;
                    if self.remaining_ == 0 {
                        return self.finish_body_(read);
                    }
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Progress {
                        read,
                        needed: self.remaining_,
                    });
                }
                StrStage::Done => {
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.consumed_,
                    });
                }
            }
        }
        self.consumed_ += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 1 })
    }
}

impl TrDecodeMachine for &mut MpStrDecodeState {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<str> for MpStrDecoder {
    type Error = MpDecodeError;
    type Machine<'a> = &'a mut MpStrDecodeState where Self: 'a;
    type Output = String;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            let bytes = core::mem::take(&mut self.state_.bytes_);
            match String::from_utf8(bytes) {
                Ok(text) => Ok(text),
                Err(err) => {
                    self.state_.bytes_ = err.into_bytes();
                    Err(self)
                }
            }
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// str（零拷贝）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `str` 的零拷贝 MessagePack 解码器。
///
/// 与 owned 版本不同：要求整条 `str` 在一次 `feed` 的稳定切片里出现，输出直接
/// 借用输入。跨段字符串请用 [`MpStrDecoder`]。
pub struct MpBorrowingStrDecoder<'buf> {
    state_: MpBorrowingStrDecodeState<'buf>,
}

impl<'buf> MpBorrowingStrDecoder<'buf> {
    /// 构造一个空的零拷贝字符串解码器。
    pub fn new() -> Self {
        MpBorrowingStrDecoder {
            state_: MpBorrowingStrDecodeState {
                value_: None,
                done_: false,
            },
        }
    }
}

impl<'buf> Default for MpBorrowingStrDecoder<'buf> {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MpBorrowingStrDecoder`] 持有的解码状态。
pub struct MpBorrowingStrDecodeState<'buf> {
    value_: Option<&'buf str>,
    done_: bool,
}

impl<'buf> MpBorrowingStrDecodeState<'buf> {
    fn feed_(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let tag = *rx.first().ok_or_else(|| {
            MpDecodeError::new_(MpDecodeKind::UnexpectedEof, 0, 0)
        })?;
        let (len, content_start) = match tag {
            TAG_FIXSTR_MIN..=TAG_FIXSTR_MAX => {
                ((tag & FIXSTR_LEN_MASK) as usize, TAG_LEN as usize)
            }
            TAG_STR8 => {
                let (next, len) = read_u8_(rx, 1)?;
                (len as usize, next)
            }
            TAG_STR16 => {
                let (next, len) = read_u16_(rx, 1)?;
                (len as usize, next)
            }
            TAG_STR32 => {
                let (next, len) = read_u32_(rx, 1)?;
                (len as usize, next)
            }
            _ => return Err(invalid_tag_(0)),
        };
        let end = take_(rx, content_start, len)?;
        let text = core::str::from_utf8(&rx[content_start..end]).map_err(|err| {
            let invalid_abs = content_start + err.valid_up_to();
            MpDecodeError::new_(MpDecodeKind::InvalidUtf8, invalid_abs, invalid_abs)
        })?;
        self.value_ = Some(text);
        self.done_ = true;
        Ok(DecodeMachineStatus::Success {
            read: end,
            sum: end,
        })
    }
}

impl<'buf> TrBorrowingDecodeMachine<'buf> for &mut MpBorrowingStrDecodeState<'buf> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl<'buf> TrBorrowingDecoder<'buf, str> for MpBorrowingStrDecoder<'buf> {
    type Error = MpDecodeError;
    type Machine<'a> = &'a mut MpBorrowingStrDecodeState<'buf> where Self: 'a;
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
// [u8]（bin）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Body,
    Done,
}

/// `[u8]` 的 MessagePack `bin` 解码器。
pub struct MpBytesDecoder {
    state_: MpBytesDecodeState,
}

impl MpBytesDecoder {
    /// 构造一个空的 `bin` 解码器。
    pub fn new() -> Self {
        MpBytesDecoder {
            state_: MpBytesDecodeState {
                bytes_: Vec::new(),
                stage_: BinStage::Tag,
                len_: 0,
                remaining_: 0,
                consumed_: 0,
                done_: false,
            },
        }
    }
}

impl Default for MpBytesDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MpBytesDecoder`] 持有的解码状态。
pub struct MpBytesDecodeState {
    bytes_: Vec<u8>,
    stage_: BinStage,
    len_: u32,
    remaining_: usize,
    consumed_: usize,
    done_: bool,
}

impl MpBytesDecodeState {
    fn finish_body_(&mut self, read: usize) -> Result<DecodeMachineStatus, MpDecodeError> {
        self.done_ = true;
        self.stage_ = BinStage::Done;
        self.consumed_ += read;
        Ok(DecodeMachineStatus::Success {
            read,
            sum: self.consumed_,
        })
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                BinStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_BIN8 => {
                            self.stage_ = BinStage::Header {
                                kind_: LenBytes::One,
                                pos_: 0,
                            };
                        }
                        TAG_BIN16 => {
                            self.stage_ = BinStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_BIN32 => {
                            self.stage_ = BinStage::Header {
                                kind_: LenBytes::Four,
                                pos_: 0,
                            };
                        }
                        _ => return Err(invalid_tag_(read - TAG_LEN as usize)),
                    }
                }
                BinStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        self.len_ = (self.len_ << BITS_PER_BYTE) | byte as u32;
                        read += TAG_LEN as usize;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        self.remaining_ = self.len_ as usize;
                        self.stage_ = BinStage::Body;
                        if self.remaining_ == 0 {
                            return self.finish_body_(read);
                        }
                    } else {
                        self.stage_ = BinStage::Header { kind_, pos_: pos };
                        self.consumed_ += read;
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    }
                }
                BinStage::Body => {
                    let take = core::cmp::min(self.remaining_, rx.len() - read);
                    self.bytes_.extend_from_slice(&rx[read..read + take]);
                    self.remaining_ -= take;
                    read += take;
                    if self.remaining_ == 0 {
                        return self.finish_body_(read);
                    }
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Progress {
                        read,
                        needed: self.remaining_,
                    });
                }
                BinStage::Done => {
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.consumed_,
                    });
                }
            }
        }
        self.consumed_ += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 1 })
    }
}

impl TrDecodeMachine for &mut MpBytesDecodeState {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<[u8]> for MpBytesDecoder {
    type Error = MpDecodeError;
    type Machine<'a> = &'a mut MpBytesDecodeState where Self: 'a;
    type Output = Vec<u8>;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            Ok(core::mem::take(&mut self.state_.bytes_))
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u64]（array）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Elements,
    Done,
}

/// `[u64]` 的 MessagePack `array` 解码器。
pub struct MpVecU64Decoder {
    state_: MpVecU64DecodeState,
}

impl MpVecU64Decoder {
    /// 构造一个空的 `array` 解码器。
    pub fn new() -> Self {
        MpVecU64Decoder {
            state_: MpVecU64DecodeState {
                values_: Vec::new(),
                stage_: ArrayStage::Tag,
                len_: 0,
                index_: 0,
                child_: None,
                consumed_: 0,
                done_: false,
            },
        }
    }
}

impl Default for MpVecU64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MpVecU64Decoder`] 持有的解码状态。
pub struct MpVecU64DecodeState {
    values_: Vec<u64>,
    stage_: ArrayStage,
    len_: u32,
    index_: usize,
    child_: Option<MpU64DecodeState>,
    consumed_: usize,
    done_: bool,
}

impl MpVecU64DecodeState {
    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                ArrayStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_FIXARRAY_MIN..=TAG_FIXARRAY_MAX => {
                            self.len_ = (tag & FIXARRAY_LEN_MASK) as u32;
                            self.index_ = 0;
                            self.stage_ = if self.len_ == 0 {
                                ArrayStage::Done
                            } else {
                                ArrayStage::Elements
                            };
                            if self.len_ == 0 {
                                self.done_ = true;
                                self.consumed_ += read;
                                return Ok(DecodeMachineStatus::Success {
                                    read,
                                    sum: self.consumed_,
                                });
                            }
                        }
                        TAG_ARRAY16 => {
                            self.stage_ = ArrayStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_ARRAY32 => {
                            self.stage_ = ArrayStage::Header {
                                kind_: LenBytes::Four,
                                pos_: 0,
                            };
                        }
                        _ => return Err(invalid_tag_(read - TAG_LEN as usize)),
                    }
                }
                ArrayStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        self.len_ = (self.len_ << BITS_PER_BYTE) | byte as u32;
                        read += TAG_LEN as usize;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        self.index_ = 0;
                        self.stage_ = if self.len_ == 0 {
                            ArrayStage::Done
                        } else {
                            ArrayStage::Elements
                        };
                        if self.len_ == 0 {
                            self.done_ = true;
                            self.consumed_ += read;
                            return Ok(DecodeMachineStatus::Success {
                                read,
                                sum: self.consumed_,
                            });
                        }
                    } else {
                        self.stage_ = ArrayStage::Header { kind_, pos_: pos };
                        self.consumed_ += read;
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    }
                }
                ArrayStage::Elements => {
                    if self.index_ >= self.len_ as usize {
                        self.stage_ = ArrayStage::Done;
                        self.done_ = true;
                        self.consumed_ += read;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.consumed_,
                        });
                    }
                    if self.child_.is_none() {
                        self.child_ = Some(MpU64DecodeState {
                            value_: 0,
                            stage_: U64Stage::Tag,
                            consumed_: 0,
                        });
                    }
                    let outcome = match self.child_.as_mut() {
                        Some(child) => child.feed_(&rx[read..]),
                        None => break,
                    };
                    match outcome {
                        Ok(DecodeMachineStatus::Progress { read: r, needed: _ }) => {
                            read += r;
                            self.consumed_ += read;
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
                        }
                        Err(err) => {
                            return Err(err.shift_(read, self.consumed_ + read));
                        }
                    }
                }
                ArrayStage::Done => {
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.consumed_,
                    });
                }
            }
        }
        self.consumed_ += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 1 })
    }
}

impl TrDecodeMachine for &mut MpVecU64DecodeState {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        (*self).feed_(rx)
    }
}

impl TrDecoder<[u64]> for MpVecU64Decoder {
    type Error = MpDecodeError;
    type Machine<'a> = &'a mut MpVecU64DecodeState where Self: 'a;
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
