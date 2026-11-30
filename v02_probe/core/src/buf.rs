//! sans-io 字节窗口。
//!
//! [`Input`] 与 [`Output`] 只描述一段连续内存和游标，不持有任何 I/O 句柄。
//! 格式层与类型层都只依赖这两个类型，因此同一套编解码逻辑可以被同步、异步、
//! 内存内三种驱动复用。

/// 输出窗口已满。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full;

/// 输入窗口：一段字节 + 读取游标。
#[derive(Debug, Clone, Copy)]
pub struct Input<'a> {
    bytes_: &'a [u8],
    position_: usize,
}

impl<'a> Input<'a> {
    /// 从字节切片构造输入窗口。
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes_: bytes,
            position_: 0,
        }
    }

    /// 剩余可读字节数。
    pub fn remaining(&self) -> usize {
        self.bytes_.len() - self.position_
    }

    /// 当前读取位置。
    pub fn position(&self) -> usize {
        self.position_
    }

    /// 保存当前读取位置，供 [`Self::restore`] 回滚。
    pub fn checkpoint(&self) -> usize {
        self.position_
    }

    /// 回滚到之前保存的位置。
    pub fn restore(&mut self, checkpoint: usize) {
        self.position_ = checkpoint.min(self.bytes_.len());
    }

    /// 查看下一个字节但不前进。
    pub fn peek(&self) -> Option<u8> {
        self.bytes_.get(self.position_).copied()
    }

    /// 读取一个字节。
    pub fn take_u8(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.position_ += 1;
        Some(byte)
    }

    /// 读取 `count` 个字节；不足时返回 `None` 且不前进。
    pub fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.position_.checked_add(count)?;
        if end > self.bytes_.len() {
            return None;
        }
        let slice = &self.bytes_[self.position_..end];
        self.position_ = end;
        Some(slice)
    }

    /// 返回输入中的一段字节；越界时返回 `None`。
    pub fn slice(&self, start: usize, end: usize) -> Option<&'a [u8]> {
        if start <= end && end <= self.bytes_.len() {
            Some(&self.bytes_[start..end])
        } else {
            None
        }
    }

    /// 判断剩余输入是否以 `prefix` 开头。
    pub fn starts_with(&self, prefix: &[u8]) -> bool {
        self.bytes_[self.position_..].starts_with(prefix)
    }

    /// 跳过 `count` 个字节；不足时返回 `false` 且不前进。
    pub fn advance(&mut self, count: usize) -> bool {
        let Some(end) = self.position_.checked_add(count) else {
            return false;
        };
        if end > self.bytes_.len() {
            return false;
        }
        self.position_ = end;
        true
    }
}

/// 输出窗口：一段可写字节 + 写入游标。
#[derive(Debug)]
pub struct Output<'a> {
    bytes_: &'a mut [u8],
    position_: usize,
}

impl<'a> Output<'a> {
    /// 从可写切片构造输出窗口。
    pub fn new(bytes: &'a mut [u8]) -> Self {
        Self {
            bytes_: bytes,
            position_: 0,
        }
    }

    /// 已写入的字节数。
    pub fn position(&self) -> usize {
        self.position_
    }

    /// 剩余可写字节数。
    pub fn remaining(&self) -> usize {
        self.bytes_.len() - self.position_
    }

    /// 写入一段字节；空间不足时返回 [`Full`] 且不写入。
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Full> {
        let end = self
            .position_
            .checked_add(bytes.len())
            .ok_or(Full)?;
        if end > self.bytes_.len() {
            return Err(Full);
        }
        self.bytes_[self.position_..end].copy_from_slice(bytes);
        self.position_ = end;
        Ok(())
    }

    /// 写入一个字节；空间不足时返回 [`Full`]。
    pub fn write_u8(&mut self, byte: u8) -> Result<(), Full> {
        if self.position_ >= self.bytes_.len() {
            return Err(Full);
        }
        self.bytes_[self.position_] = byte;
        self.position_ += 1;
        Ok(())
    }
}
