//! JSON 基础类型编码器。
//!
//! 当前实现先把一个值的 JSON 字节预生成到 [`JsonEncoder`] 里，再由
//! [`JsonSinkMachine`] 按 `feed` 的输出缓冲分片写出。这是阶段性实现，
//! 后续可以替换成逐 token 推进的状态机而不影响对外 trait。

use core::marker::PhantomData;

use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::error_::{JsonEncodeError, JsonEncodeKind};

/// JSON 基础类型编码器。
///
/// `T` 是值的逻辑类型，因此同一个类型可以服务 `u64`、`str`、`[u8]` 等；
/// 具体构造函数见 [`JsonEncoder::<u64>::new`] 等。
pub struct JsonEncoder<T: ?Sized> {
    bytes_: Vec<u8>,
    error_: Option<JsonEncodeKind>,
    marker_: PhantomData<fn() -> *const T>,
}

impl<T: ?Sized> JsonEncoder<T> {
    fn from_parts_(bytes: Vec<u8>, error: Option<JsonEncodeKind>) -> Self {
        JsonEncoder {
            bytes_: bytes,
            error_: error,
            marker_: PhantomData,
        }
    }
}

/// `u64` 的 JSON 编码器。
pub type JsonU64Encoder = JsonEncoder<u64>;

/// `str` 的 JSON 编码器。
pub type JsonStrEncoder = JsonEncoder<str>;

/// `[u8]` 的 JSON 编码器（按数字数组编码）。
pub type JsonBytesEncoder = JsonEncoder<[u8]>;

/// `[u64]` 的 JSON 编码器。
pub type JsonVecU64Encoder = JsonEncoder<[u64]>;

impl JsonU64Encoder {
    /// 编码一个 `u64`。
    pub fn new(value: u64) -> Self {
        Self::from_parts_(value.to_string().into_bytes(), None)
    }
}

impl JsonStrEncoder {
    /// 编码一个字符串。
    ///
    /// 本实现不支持转义：遇到 `"`、`\` 或控制字符时记录
    /// [`JsonEncodeKind::InvalidString`]，并只保留已确认合法的前缀（含开引号）。
    pub fn new(value: &str) -> Self {
        let mut bytes = Vec::new();
        bytes.push(b'"');
        let mut error = None;
        for &byte in value.as_bytes() {
            if byte == b'"' || byte == b'\\' || byte < 0x20 {
                error = Some(JsonEncodeKind::InvalidString);
                break;
            }
            bytes.push(byte);
        }
        if error.is_none() {
            bytes.push(b'"');
        }
        Self::from_parts_(bytes, error)
    }
}

impl JsonBytesEncoder {
    /// 编码一个字节数组（JSON 没有二进制类型，按数字数组写出）。
    pub fn new(value: &[u8]) -> Self {
        let values: Vec<u64> = value.iter().map(|value| *value as u64).collect();
        Self::from_parts_(encode_array_(&values), None)
    }
}

impl JsonVecU64Encoder {
    /// 编码一个 `u64` 数组。
    pub fn new(value: &[u64]) -> Self {
        Self::from_parts_(encode_array_(value), None)
    }
}

fn encode_array_(values: &[u64]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(b'[');
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(value.to_string().as_bytes());
    }
    out.push(b']');
    out
}

/// 由 [`JsonEncoder`] 产生的编码状态机。
///
/// 通常不需要直接构造；通过 [`TrEncoder::machine`] 获取。
pub struct JsonSinkMachine<'a, T: ?Sized> {
    enc_: &'a mut JsonEncoder<T>,
    pos_: usize,
}

impl<T: ?Sized> TrEncodeMachine for JsonSinkMachine<'_, T> {
    type Error = JsonEncodeError;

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
            // 前缀已经全部写出；本次有效写入量就是 written。
            return Err(JsonEncodeError::new_(kind, written, self.pos_));
        }
        Ok(EncodeMachineStatus::Success {
            written,
            sum: self.pos_,
        })
    }
}

impl<T: ?Sized> TrEncoder<T> for JsonEncoder<T> {
    type Error = JsonEncodeError;
    type Machine<'a> = JsonSinkMachine<'a, T> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonSinkMachine {
            enc_: self,
            pos_: 0,
        }
    }
}
