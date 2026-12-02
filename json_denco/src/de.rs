//! JSON 基础类型解码器。
//!
//! 当前实现按“整条消息一次 `feed`”解析，不做跨段增量解析；这是阶段性实现，
//! trait 形状与错误偏移已经按正式契约设计，后续可以替换为增量状态机。

use abs_denco::de::{
    DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder, TrDecodeMachine,
    TrDecoder,
};

use crate::error_::{JsonDecodeError, JsonDecodeKind};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解析辅助
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn parse_u64_(rx: &[u8], start: usize) -> Result<(usize, u64), JsonDecodeError> {
    let mut index = start;
    let mut value = 0u64;
    while let Some(&byte) = rx.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        let digit = (byte - b'0') as u64;
        value = value
            .checked_mul(10)
            .and_then(|current| current.checked_add(digit))
            .ok_or_else(|| {
                JsonDecodeError::new_(JsonDecodeKind::NumberOverflow, index, index)
            })?;
        index += 1;
    }
    if index == start {
        return if start >= rx.len() {
            Err(JsonDecodeError::new_(
                JsonDecodeKind::UnexpectedEof,
                start,
                start,
            ))
        } else {
            Err(JsonDecodeError::new_(
                JsonDecodeKind::InvalidSyntax,
                start,
                start,
            ))
        };
    }
    Ok((index, value))
}

fn parse_array_u64_(rx: &[u8]) -> Result<(usize, Vec<u64>), JsonDecodeError> {
    let mut index = 0usize;
    if rx.get(index) != Some(&b'[') {
        return Err(JsonDecodeError::new_(
            JsonDecodeKind::InvalidSyntax,
            index,
            index,
        ));
    }
    index += 1;
    let mut values = Vec::new();
    loop {
        if rx.get(index) == Some(&b']') {
            index += 1;
            return Ok((index, values));
        }
        let (next, value) = parse_u64_(rx, index)?;
        values.push(value);
        index = next;
        match rx.get(index) {
            Some(b',') => index += 1,
            Some(b']') => {
                index += 1;
                return Ok((index, values));
            }
            Some(_) => {
                return Err(JsonDecodeError::new_(
                    JsonDecodeKind::InvalidSyntax,
                    index,
                    index,
                ));
            }
            None => {
                return Err(JsonDecodeError::new_(
                    JsonDecodeKind::UnexpectedEof,
                    index,
                    index,
                ));
            }
        }
    }
}

fn parse_str_(rx: &[u8]) -> Result<(usize, String), JsonDecodeError> {
    let mut index = 0usize;
    if rx.get(index) != Some(&b'"') {
        return Err(JsonDecodeError::new_(
            JsonDecodeKind::InvalidSyntax,
            index,
            index,
        ));
    }
    index += 1;
    let mut out = String::new();
    loop {
        match rx.get(index) {
            None => {
                return Err(JsonDecodeError::new_(
                    JsonDecodeKind::UnexpectedEof,
                    index,
                    index,
                ));
            }
            Some(&b'"') => return Ok((index + 1, out)),
            Some(&b'\\') => {
                index += 1;
                match rx.get(index) {
                    Some(&b'"') => out.push('"'),
                    Some(&b'\\') => out.push('\\'),
                    Some(&b'n') => out.push('\n'),
                    Some(&b't') => out.push('\t'),
                    Some(_) => {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            index,
                            index,
                        ));
                    }
                    None => {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::UnexpectedEof,
                            index,
                            index,
                        ));
                    }
                }
                index += 1;
            }
            Some(&byte) if byte < 0x20 => {
                return Err(JsonDecodeError::new_(
                    JsonDecodeKind::InvalidSyntax,
                    index,
                    index,
                ));
            }
            Some(&byte) => {
                out.push(byte as char);
                index += 1;
            }
        }
    }
}

fn parse_borrowed_str_(
    rx: &[u8],
) -> Result<(usize, &str), JsonDecodeError> {
    let mut index = 0usize;
    if rx.get(index) != Some(&b'"') {
        return Err(JsonDecodeError::new_(
            JsonDecodeKind::InvalidSyntax,
            index,
            index,
        ));
    }
    index += 1;
    let start = index;
    loop {
        match rx.get(index) {
            None => {
                return Err(JsonDecodeError::new_(
                    JsonDecodeKind::UnexpectedEof,
                    index,
                    index,
                ));
            }
            Some(&b'"') => {
                let text = core::str::from_utf8(&rx[start..index]).map_err(|_| {
                    JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, index, index)
                })?;
                return Ok((index + 1, text));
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// u64
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `u64` 的 JSON 解码器。
pub struct JsonU64Decoder {
    value_: u64,
    done_: bool,
}

impl JsonU64Decoder {
    /// 构造一个空的 `u64` 解码器。
    pub fn new() -> Self {
        JsonU64Decoder {
            value_: 0,
            done_: false,
        }
    }
}

impl Default for JsonU64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonU64Decoder`] 的解码状态机。
pub struct JsonU64Machine<'a> {
    dec_: &'a mut JsonU64Decoder,
}

impl TrDecodeMachine for JsonU64Machine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_u64_(rx, 0)?;
        self.dec_.value_ = value;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<u64> for JsonU64Decoder {
    type Error = JsonDecodeError;
    type Machine<'a> = JsonU64Machine<'a>;
    type Output = u64;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonU64Machine { dec_: self }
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

/// `str` 的 owned JSON 解码器。
pub struct JsonStrDecoder {
    value_: String,
    done_: bool,
}

impl JsonStrDecoder {
    /// 构造一个空的字符串解码器。
    pub fn new() -> Self {
        JsonStrDecoder {
            value_: String::new(),
            done_: false,
        }
    }
}

impl Default for JsonStrDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonStrDecoder`] 的解码状态机。
pub struct JsonStrMachine<'a> {
    dec_: &'a mut JsonStrDecoder,
}

impl TrDecodeMachine for JsonStrMachine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_str_(rx)?;
        self.dec_.value_ = value;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<str> for JsonStrDecoder {
    type Error = JsonDecodeError;
    type Machine<'a> = JsonStrMachine<'a>;
    type Output = String;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonStrMachine { dec_: self }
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

/// `str` 的零拷贝 JSON 解码器：只接受无转义的字符串。
pub struct JsonBorrowingStrDecoder<'buf> {
    value_: Option<&'buf str>,
    done_: bool,
}

impl<'buf> JsonBorrowingStrDecoder<'buf> {
    /// 构造一个空的零拷贝字符串解码器。
    pub fn new() -> Self {
        JsonBorrowingStrDecoder {
            value_: None,
            done_: false,
        }
    }
}

impl<'buf> Default for JsonBorrowingStrDecoder<'buf> {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonBorrowingStrDecoder`] 的解码状态机。
pub struct JsonBorrowingStrMachine<'a, 'buf> {
    dec_: &'a mut JsonBorrowingStrDecoder<'buf>,
}

impl<'buf, 'a> TrBorrowingDecodeMachine<'buf> for JsonBorrowingStrMachine<'a, 'buf> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_borrowed_str_(rx)?;
        self.dec_.value_ = Some(value);
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl<'buf> TrBorrowingDecoder<'buf, str> for JsonBorrowingStrDecoder<'buf> {
    type Error = JsonDecodeError;
    type Machine<'a> = JsonBorrowingStrMachine<'a, 'buf> where Self: 'a;
    type Output = &'buf str;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonBorrowingStrMachine { dec_: self }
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

/// `[u8]` 的 JSON 数字数组解码器。
pub struct JsonBytesDecoder {
    value_: Vec<u8>,
    done_: bool,
}

impl JsonBytesDecoder {
    /// 构造一个空的字节数组解码器。
    pub fn new() -> Self {
        JsonBytesDecoder {
            value_: Vec::new(),
            done_: false,
        }
    }
}

impl Default for JsonBytesDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonBytesDecoder`] 的解码状态机。
pub struct JsonBytesMachine<'a> {
    dec_: &'a mut JsonBytesDecoder,
}

impl TrDecodeMachine for JsonBytesMachine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, values) = parse_array_u64_(rx)?;
        let mut bytes = Vec::with_capacity(values.len());
        for (index, value) in values.into_iter().enumerate() {
            let byte = u8::try_from(value).map_err(|_| {
                JsonDecodeError::new_(JsonDecodeKind::NumberOverflow, index, index)
            })?;
            bytes.push(byte);
        }
        self.dec_.value_ = bytes;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<[u8]> for JsonBytesDecoder {
    type Error = JsonDecodeError;
    type Machine<'a> = JsonBytesMachine<'a>;
    type Output = Vec<u8>;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonBytesMachine { dec_: self }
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

/// `[u64]` 的 JSON 数组解码器。
pub struct JsonVecU64Decoder {
    value_: Vec<u64>,
    done_: bool,
}

impl JsonVecU64Decoder {
    /// 构造一个空的 `u64` 数组解码器。
    pub fn new() -> Self {
        JsonVecU64Decoder {
            value_: Vec::new(),
            done_: false,
        }
    }
}

impl Default for JsonVecU64Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// [`JsonVecU64Decoder`] 的解码状态机。
pub struct JsonVecU64Machine<'a> {
    dec_: &'a mut JsonVecU64Decoder,
}

impl TrDecodeMachine for JsonVecU64Machine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, values) = parse_array_u64_(rx)?;
        self.dec_.value_ = values;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<[u64]> for JsonVecU64Decoder {
    type Error = JsonDecodeError;
    type Machine<'a> = JsonVecU64Machine<'a>;
    type Output = Vec<u64>;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonVecU64Machine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}
