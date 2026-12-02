//! MessagePack 基础类型解码器。
//!
//! 当前实现按“整条消息一次 `feed`”解析，不做跨段增量解析；trait 形状与错误
//! 偏移已经按正式契约设计。

use abs_denco::de::{
    DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder, TrDecodeMachine,
    TrDecoder,
};

use crate::error_::{MpDecodeError, MpDecodeKind};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解析辅助
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn unexpected_eof_(read: usize) -> MpDecodeError {
    MpDecodeError::new_(MpDecodeKind::UnexpectedEof, read, read)
}

fn invalid_tag_(read: usize) -> MpDecodeError {
    MpDecodeError::new_(MpDecodeKind::InvalidTag, read, read)
}

fn take_(rx: &[u8], index: usize, count: usize) -> Result<usize, MpDecodeError> {
    let end = index
        .checked_add(count)
        .ok_or_else(|| MpDecodeError::new_(MpDecodeKind::LengthOverflow, index, index))?;
    if end > rx.len() {
        return Err(unexpected_eof_(rx.len()));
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

fn parse_u64_(rx: &[u8], start: usize) -> Result<(usize, u64), MpDecodeError> {
    let tag = *rx.get(start).ok_or_else(|| unexpected_eof_(start))?;
    match tag {
        0x00..=0x7f => Ok((start + 1, tag as u64)),
        0xcc => {
            let (next, value) = read_u8_(rx, start + 1)?;
            Ok((next, value as u64))
        }
        0xcd => {
            let (next, value) = read_u16_(rx, start + 1)?;
            Ok((next, value as u64))
        }
        0xce => {
            let (next, value) = read_u32_(rx, start + 1)?;
            Ok((next, value as u64))
        }
        0xcf => {
            let end = take_(rx, start + 1, 8)?;
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&rx[start + 1..end]);
            Ok((end, u64::from_be_bytes(bytes)))
        }
        _ => Err(invalid_tag_(start)),
    }
}

/// 返回 `(结束位置, 正文起点, 正文)`。
fn parse_str_chunk_(
    rx: &[u8],
    start: usize,
) -> Result<(usize, usize, &[u8]), MpDecodeError> {
    let tag = *rx.get(start).ok_or_else(|| unexpected_eof_(start))?;
    let (len, content_start) = match tag {
        0xa0..=0xbf => ((tag & 0x1f) as usize, start + 1),
        0xd9 => {
            let (next, len) = read_u8_(rx, start + 1)?;
            (len as usize, next)
        }
        0xda => {
            let (next, len) = read_u16_(rx, start + 1)?;
            (len as usize, next)
        }
        0xdb => {
            let (next, len) = read_u32_(rx, start + 1)?;
            (len as usize, next)
        }
        _ => return Err(invalid_tag_(start)),
    };
    let end = take_(rx, content_start, len)?;
    Ok((end, content_start, &rx[content_start..end]))
}

fn parse_str_(rx: &[u8]) -> Result<(usize, String), MpDecodeError> {
    let (end, content_start, bytes) = parse_str_chunk_(rx, 0)?;
    let text = core::str::from_utf8(bytes).map_err(|err| {
        let read = content_start + err.valid_up_to();
        MpDecodeError::new_(MpDecodeKind::InvalidUtf8, read, read)
    })?;
    Ok((end, text.to_owned()))
}

fn parse_borrowed_str_(rx: &[u8]) -> Result<(usize, &str), MpDecodeError> {
    let (end, content_start, bytes) = parse_str_chunk_(rx, 0)?;
    let text = core::str::from_utf8(bytes).map_err(|err| {
        let read = content_start + err.valid_up_to();
        MpDecodeError::new_(MpDecodeKind::InvalidUtf8, read, read)
    })?;
    Ok((end, text))
}

fn parse_bin_(rx: &[u8]) -> Result<(usize, Vec<u8>), MpDecodeError> {
    let tag = *rx.first().ok_or_else(|| unexpected_eof_(0))?;
    let (len, content_start) = match tag {
        0xc4 => {
            let (next, len) = read_u8_(rx, 1)?;
            (len as usize, next)
        }
        0xc5 => {
            let (next, len) = read_u16_(rx, 1)?;
            (len as usize, next)
        }
        0xc6 => {
            let (next, len) = read_u32_(rx, 1)?;
            (len as usize, next)
        }
        _ => return Err(invalid_tag_(0)),
    };
    let end = take_(rx, content_start, len)?;
    Ok((end, rx[content_start..end].to_vec()))
}

fn parse_array_u64_(rx: &[u8]) -> Result<(usize, Vec<u64>), MpDecodeError> {
    let tag = *rx.first().ok_or_else(|| unexpected_eof_(0))?;
    let mut index = 0usize;
    let len = match tag {
        0x90..=0x9f => {
            index += 1;
            (tag & 0x0f) as usize
        }
        0xdc => {
            let (next, len) = read_u16_(rx, 1)?;
            index = next;
            len as usize
        }
        0xdd => {
            let (next, len) = read_u32_(rx, 1)?;
            index = next;
            len as usize
        }
        _ => return Err(invalid_tag_(0)),
    };
    let mut values = Vec::new();
    for _ in 0..len {
        let (next, value) = parse_u64_(rx, index)?;
        values.push(value);
        index = next;
    }
    Ok((index, values))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// u64
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `u64` 的 MessagePack 解码器。
pub struct MpU64Decoder {
    value_: u64,
    done_: bool,
}

impl MpU64Decoder {
    /// 构造一个空的 `u64` 解码器。
    pub fn new() -> Self {
        MpU64Decoder {
            value_: 0,
            done_: false,
        }
    }
}

impl Default for MpU64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MpU64Decoder`] 的解码状态机。
pub struct MpU64Machine<'a> {
    dec_: &'a mut MpU64Decoder,
}

impl TrDecodeMachine for MpU64Machine<'_> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_u64_(rx, 0)?;
        self.dec_.value_ = value;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<u64> for MpU64Decoder {
    type Error = MpDecodeError;
    type Machine<'a> = MpU64Machine<'a>;
    type Output = u64;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpU64Machine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// str（owned）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `str` 的 owned MessagePack 解码器。
pub struct MpStrDecoder {
    value_: String,
    done_: bool,
}

impl MpStrDecoder {
    /// 构造一个空的字符串解码器。
    pub fn new() -> Self {
        MpStrDecoder {
            value_: String::new(),
            done_: false,
        }
    }
}

impl Default for MpStrDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MpStrDecoder`] 的解码状态机。
pub struct MpStrMachine<'a> {
    dec_: &'a mut MpStrDecoder,
}

impl TrDecodeMachine for MpStrMachine<'_> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_str_(rx)?;
        self.dec_.value_ = value;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<str> for MpStrDecoder {
    type Error = MpDecodeError;
    type Machine<'a> = MpStrMachine<'a>;
    type Output = String;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpStrMachine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// str（零拷贝）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `str` 的零拷贝 MessagePack 解码器。
pub struct MpBorrowingStrDecoder<'buf> {
    value_: Option<&'buf str>,
    done_: bool,
}

impl<'buf> MpBorrowingStrDecoder<'buf> {
    /// 构造一个空的零拷贝字符串解码器。
    pub fn new() -> Self {
        MpBorrowingStrDecoder {
            value_: None,
            done_: false,
        }
    }
}

impl<'buf> Default for MpBorrowingStrDecoder<'buf> {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MpBorrowingStrDecoder`] 的解码状态机。
pub struct MpBorrowingStrMachine<'a, 'buf> {
    dec_: &'a mut MpBorrowingStrDecoder<'buf>,
}

impl<'buf, 'a> TrBorrowingDecodeMachine<'buf> for MpBorrowingStrMachine<'a, 'buf> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_borrowed_str_(rx)?;
        self.dec_.value_ = Some(value);
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl<'buf> TrBorrowingDecoder<'buf, str> for MpBorrowingStrDecoder<'buf> {
    type Error = MpDecodeError;
    type Machine<'a> = MpBorrowingStrMachine<'a, 'buf> where Self: 'a;
    type Output = &'buf str;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpBorrowingStrMachine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            self.value_.ok_or(self)
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u8]
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `[u8]` 的 MessagePack `bin` 解码器。
pub struct MpBytesDecoder {
    value_: Vec<u8>,
    done_: bool,
}

impl MpBytesDecoder {
    /// 构造一个空的字节数组解码器。
    pub fn new() -> Self {
        MpBytesDecoder {
            value_: Vec::new(),
            done_: false,
        }
    }
}

impl Default for MpBytesDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MpBytesDecoder`] 的解码状态机。
pub struct MpBytesMachine<'a> {
    dec_: &'a mut MpBytesDecoder,
}

impl TrDecodeMachine for MpBytesMachine<'_> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_bin_(rx)?;
        self.dec_.value_ = value;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<[u8]> for MpBytesDecoder {
    type Error = MpDecodeError;
    type Machine<'a> = MpBytesMachine<'a>;
    type Output = Vec<u8>;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpBytesMachine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u64]
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `[u64]` 的 MessagePack `array` 解码器。
pub struct MpVecU64Decoder {
    value_: Vec<u64>,
    done_: bool,
}

impl MpVecU64Decoder {
    /// 构造一个空的 `u64` 数组解码器。
    pub fn new() -> Self {
        MpVecU64Decoder {
            value_: Vec::new(),
            done_: false,
        }
    }
}

impl Default for MpVecU64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MpVecU64Decoder`] 的解码状态机。
pub struct MpVecU64Machine<'a> {
    dec_: &'a mut MpVecU64Decoder,
}

impl TrDecodeMachine for MpVecU64Machine<'_> {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_array_u64_(rx)?;
        self.dec_.value_ = value;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<[u64]> for MpVecU64Decoder {
    type Error = MpDecodeError;
    type Machine<'a> = MpVecU64Machine<'a>;
    type Output = Vec<u64>;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpVecU64Machine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}
