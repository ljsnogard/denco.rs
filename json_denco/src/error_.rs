//! JSON 编解码错误类型。

use core::fmt;

use abs_denco::{
    de::TrDecodeError,
    en::TrEncodeError,
};

/// JSON 编码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonEncodeErrKind {
    /// 字符串里出现了本实现不支持转义的字符（`"`、`\`、控制字符）。
    InvalidString,
}

/// JSON 编码错误：携带失败前已写出的字节数。
///
/// 例如编码 `"ab\u{1}"` 时，开引号和 `ab` 已经写出，直到控制字符才失败；
/// 驱动通过 [`TrEncodeError::written`] / [`TrEncodeError::sum`] 知道有效前缀。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonEncodeError {
    kind_: JsonEncodeErrKind,
    written_: usize,
    sum_: usize,
}

impl JsonEncodeError {
    pub(crate) fn new_(kind: JsonEncodeErrKind, written: usize, sum: usize) -> Self {
        JsonEncodeError {
            kind_: kind,
            written_: written,
            sum_: sum,
        }
    }

    /// 错误种类。
    pub const fn kind(&self) -> JsonEncodeErrKind {
        self.kind_
    }

    /// 父状态机上抛子状态机错误时，把「父已写出的前缀」加到偏移上。
    pub(crate) fn shift_(self, written: usize, sum: usize) -> Self {
        JsonEncodeError {
            kind_: self.kind_,
            written_: self.written_ + written,
            sum_: self.sum_ + sum,
        }
    }
}

impl fmt::Display for JsonEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "JSON 编码失败（{:?}），本次写入 {}，累计 {} 字节",
            self.kind_, self.written_, self.sum_
        )
    }
}

impl core::error::Error for JsonEncodeError {}

impl TrEncodeError for JsonEncodeError {
    fn written(&self) -> usize {
        self.written_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}

/// JSON 解码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonDecodeKind {
    /// 语法不合法。
    InvalidSyntax,
    /// 数字超出目标类型范围。
    NumberOverflow,
    /// 输入提前结束。
    UnexpectedEof,
    /// 本实现不支持该转义。
    UnsupportedEscape,
}

/// JSON 解码错误：携带失败位置的 `read` / `sum`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonDecodeError {
    kind_: JsonDecodeKind,
    read_: usize,
    sum_: usize,
}

impl JsonDecodeError {
    pub(crate) fn new_(kind: JsonDecodeKind, read: usize, sum: usize) -> Self {
        JsonDecodeError {
            kind_: kind,
            read_: read,
            sum_: sum,
        }
    }

    /// 错误种类。
    pub const fn kind(&self) -> JsonDecodeKind {
        self.kind_
    }

    /// 父状态机上抛子状态机错误时，把「父已消费的前缀」加到偏移上。
    pub(crate) fn shift_(self, read: usize, sum: usize) -> Self {
        JsonDecodeError {
            kind_: self.kind_,
            read_: self.read_ + read,
            sum_: self.sum_ + sum,
        }
    }
}

impl fmt::Display for JsonDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "JSON 解码失败（{:?}），非法输入偏移 {}，累计 {} 字节",
            self.kind_, self.read_, self.sum_
        )
    }
}

impl core::error::Error for JsonDecodeError {}

impl TrDecodeError for JsonDecodeError {
    fn read(&self) -> usize {
        self.read_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}
