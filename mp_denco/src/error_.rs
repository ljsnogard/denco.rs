//! MessagePack 编解码错误类型。

use core::fmt;

use abs_denco::{
    de::TrDecodeError,
    en::TrEncodeError,
};

/// MessagePack 编码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpEncodeKind {
    /// 长度超出 MessagePack 的 32 位长度字段。
    LengthOverflow,
}

/// MessagePack 编码错误：携带失败前已写出的字节数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MpEncodeError {
    kind_: MpEncodeKind,
    written_: usize,
    sum_: usize,
}

impl MpEncodeError {
    pub(crate) fn new_(kind: MpEncodeKind, written: usize, sum: usize) -> Self {
        MpEncodeError {
            kind_: kind,
            written_: written,
            sum_: sum,
        }
    }

    /// 错误种类。
    pub const fn kind(&self) -> MpEncodeKind {
        self.kind_
    }

    /// 父状态机上抛子状态机错误时，把「父已写出的前缀」加到偏移上。
    pub(crate) fn shift_(self, written: usize, sum: usize) -> Self {
        MpEncodeError {
            kind_: self.kind_,
            written_: self.written_ + written,
            sum_: self.sum_ + sum,
        }
    }
}

impl fmt::Display for MpEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "MessagePack 编码失败（{:?}），本次写入 {}，累计 {} 字节",
            self.kind_, self.written_, self.sum_
        )
    }
}

impl core::error::Error for MpEncodeError {}

impl TrEncodeError for MpEncodeError {
    fn written(&self) -> usize {
        self.written_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}

/// MessagePack 解码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpDecodeKind {
    /// 当前 tag 不是本实现支持的类型。
    InvalidTag,
    /// 输入提前结束。
    UnexpectedEof,
    /// 长度字段超出 `usize`。
    LengthOverflow,
    /// 字符串不是合法 UTF-8。
    InvalidUtf8,
}

/// MessagePack 解码错误：携带失败位置的 `read` / `sum`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MpDecodeError {
    kind_: MpDecodeKind,
    read_: usize,
    sum_: usize,
}

impl MpDecodeError {
    pub(crate) fn new_(kind: MpDecodeKind, read: usize, sum: usize) -> Self {
        MpDecodeError {
            kind_: kind,
            read_: read,
            sum_: sum,
        }
    }

    /// 错误种类。
    pub const fn kind(&self) -> MpDecodeKind {
        self.kind_
    }

    /// 父状态机上抛子状态机错误时，把「父已消费的前缀」加到偏移上。
    pub(crate) fn shift_(self, read: usize, sum: usize) -> Self {
        MpDecodeError {
            kind_: self.kind_,
            read_: self.read_ + read,
            sum_: self.sum_ + sum,
        }
    }
}

impl fmt::Display for MpDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "MessagePack 解码失败（{:?}），非法输入偏移 {}，累计 {} 字节",
            self.kind_, self.read_, self.sum_
        )
    }
}

impl core::error::Error for MpDecodeError {}

impl TrDecodeError for MpDecodeError {
    fn read(&self) -> usize {
        self.read_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}
