//! MessagePack 基础类型编码器。
//!
//! 与 JSON 阶段实现一样，当前先预生成完整字节，再由 sink 状态机分片写出。

use core::marker::PhantomData;

use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::error_::{MpEncodeError, MpEncodeKind};

/// MessagePack 基础类型编码器。
pub struct MpEncoder<T: ?Sized> {
    bytes_: Vec<u8>,
    error_: Option<MpEncodeKind>,
    marker_: PhantomData<fn() -> *const T>,
}

impl<T: ?Sized> MpEncoder<T> {
    fn from_parts_(bytes: Vec<u8>, error: Option<MpEncodeKind>) -> Self {
        MpEncoder {
            bytes_: bytes,
            error_: error,
            marker_: PhantomData,
        }
    }
}

/// `u64` 的 MessagePack 编码器。
pub type MpU64Encoder = MpEncoder<u64>;

/// `str` 的 MessagePack 编码器。
pub type MpStrEncoder = MpEncoder<str>;

/// `[u8]` 的 MessagePack 编码器（`bin` 类型）。
pub type MpBytesEncoder = MpEncoder<[u8]>;

/// `[u64]` 的 MessagePack 编码器（`array` 类型）。
pub type MpVecU64Encoder = MpEncoder<[u64]>;

impl MpU64Encoder {
    /// 编码一个 `u64`。
    pub fn new(value: u64) -> Self {
        let mut bytes = Vec::new();
        encode_u64_(&mut bytes, value);
        Self::from_parts_(bytes, None)
    }
}

impl MpStrEncoder {
    /// 编码一个字符串。
    pub fn new(value: &str) -> Self {
        match encode_str_(value.as_bytes()) {
            Ok(bytes) => Self::from_parts_(bytes, None),
            Err(kind) => Self::from_parts_(Vec::new(), Some(kind)),
        }
    }
}

impl MpBytesEncoder {
    /// 编码一个字节数组为 MessagePack `bin`。
    pub fn new(value: &[u8]) -> Self {
        match encode_bin_(value) {
            Ok(bytes) => Self::from_parts_(bytes, None),
            Err(kind) => Self::from_parts_(Vec::new(), Some(kind)),
        }
    }
}

impl MpVecU64Encoder {
    /// 编码一个 `u64` 数组为 MessagePack `array`。
    pub fn new(value: &[u64]) -> Self {
        match encode_array_u64_(value) {
            Ok(bytes) => Self::from_parts_(bytes, None),
            Err(kind) => Self::from_parts_(Vec::new(), Some(kind)),
        }
    }
}

fn encode_u64_(out: &mut Vec<u8>, value: u64) {
    if value <= 0x7f {
        out.push(value as u8);
    } else if value <= u8::MAX as u64 {
        out.push(0xcc);
        out.push(value as u8);
    } else if value <= u16::MAX as u64 {
        out.push(0xcd);
        out.extend_from_slice(&(value as u16).to_be_bytes());
    } else if value <= u32::MAX as u64 {
        out.push(0xce);
        out.extend_from_slice(&(value as u32).to_be_bytes());
    } else {
        out.push(0xcf);
        out.extend_from_slice(&value.to_be_bytes());
    }
}

fn checked_len_(len: usize) -> Result<u32, MpEncodeKind> {
    u32::try_from(len).map_err(|_| MpEncodeKind::LengthOverflow)
}

fn encode_str_(value: &[u8]) -> Result<Vec<u8>, MpEncodeKind> {
    let len = checked_len_(value.len())?;
    let mut out = Vec::with_capacity(value.len() + 5);
    if len <= 31 {
        out.push(0xa0 | len as u8);
    } else if len <= u8::MAX as u32 {
        out.push(0xd9);
        out.push(len as u8);
    } else if len <= u16::MAX as u32 {
        out.push(0xda);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xdb);
        out.extend_from_slice(&len.to_be_bytes());
    }
    out.extend_from_slice(value);
    Ok(out)
}

fn encode_bin_(value: &[u8]) -> Result<Vec<u8>, MpEncodeKind> {
    let len = checked_len_(value.len())?;
    let mut out = Vec::with_capacity(value.len() + 5);
    if len <= u8::MAX as u32 {
        out.push(0xc4);
        out.push(len as u8);
    } else if len <= u16::MAX as u32 {
        out.push(0xc5);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xc6);
        out.extend_from_slice(&len.to_be_bytes());
    }
    out.extend_from_slice(value);
    Ok(out)
}

fn encode_array_u64_(values: &[u64]) -> Result<Vec<u8>, MpEncodeKind> {
    let len = checked_len_(values.len())?;
    let mut out = Vec::with_capacity(values.len() * 9 + 5);
    if len <= 15 {
        out.push(0x90 | len as u8);
    } else if len <= u16::MAX as u32 {
        out.push(0xdc);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xdd);
        out.extend_from_slice(&len.to_be_bytes());
    }
    for value in values {
        encode_u64_(&mut out, *value);
    }
    Ok(out)
}

/// 由 [`MpEncoder`] 产生的编码状态机。
pub struct MpSinkMachine<'a, T: ?Sized> {
    enc_: &'a mut MpEncoder<T>,
    pos_: usize,
}

impl<T: ?Sized> TrEncodeMachine for MpSinkMachine<'_, T> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let remaining = self.enc_.bytes_.len() - self.pos_;
        let written = core::cmp::min(remaining, tx.len());
        tx[..written].copy_from_slice(&self.enc_.bytes_[self.pos_..self.pos_ + written]);
        self.pos_ += written;
        if self.pos_ < self.enc_.bytes_.len() {
            return Ok(EncodeMachineStatus::Progress {
                written,
                needed: self.enc_.bytes_.len() - self.pos_,
            });
        }
        if let Some(kind) = self.enc_.error_.take() {
            return Err(MpEncodeError::new_(kind, written, self.pos_));
        }
        Ok(EncodeMachineStatus::Success {
            written,
            sum: self.pos_,
        })
    }
}

impl<T: ?Sized> TrEncoder<T> for MpEncoder<T> {
    type Error = MpEncodeError;
    type Machine<'a> = MpSinkMachine<'a, T> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpSinkMachine {
            enc_: self,
            pos_: 0,
        }
    }
}
