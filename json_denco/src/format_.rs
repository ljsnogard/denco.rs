//! JSON 的 format-layer：字符串 token 的字节表示与扫描。
//!
//! 这一层只回答「JSON 字符串 token 长什么样」：
//!
//! - 编码：开引号、转义、闭引号；输出写进调用方给的 `tx`；
//! - 解码 sink 路径：把反转义后的字节写进 decoder 提供的 `Vec<u8, A>`；
//! - 解码 span 路径：在稳定输入里定位无转义字符串，返回 `&'buf str`。
//!
//! 它不拥有输出目标、不创建 arena、不接触 IO/驱动/同步异步。

use alloc::vec::Vec;
use core::alloc::Allocator;

use crate::error_::{JsonDecodeError, JsonDecodeKind, JsonEncodeKind};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 编码格式错误：只携带格式 kind 和本次调用已写出的字节数。
pub(crate) struct EncodeFormatError {
    pub(crate) kind_: JsonEncodeKind,
    pub(crate) written_: usize,
}

/// JSON 字符串编码的 format 状态。
///
/// 只保存「一个转义序列写到一半」的小 scratch；不保存字符串正文，也不拥有
/// 输出缓冲。
pub(crate) struct EncodeFormat {
    pending_: [u8; 6usize],
    pending_len_: usize,
    pending_pos_: usize,
}

impl EncodeFormat {
    pub(crate) fn new_() -> Self {
        EncodeFormat {
            pending_: [0u8; 6usize],
            pending_len_: 0,
            pending_pos_: 0,
        }
    }

    /// 写出 JSON 字符串的开引号；返回写出字节数。
    pub(crate) fn write_open(&self, tx: &mut [u8]) -> usize {
        if tx.is_empty() {
            return 0;
        }
        tx[0] = b'"';
        1
    }

    /// 写出 JSON 字符串的闭引号；返回写出字节数。
    pub(crate) fn write_close(&self, tx: &mut [u8]) -> usize {
        if tx.is_empty() {
            return 0;
        }
        tx[0] = b'"';
        1
    }

    /// 写出字符串正文的下一段。
    ///
    /// 返回值 `(consumed, written)`：消费了多少输入字节、写入了多少输出字节。
    /// 需要转义但当前 `tx` 放不下完整转义序列时，把序列放进 `pending_`，消费
    /// 输入字节并返回，下一次调用先冲刷 pending。
    pub(crate) fn write_body(
        &mut self,
        src: &[u8],
        tx: &mut [u8],
    ) -> Result<(usize, usize), EncodeFormatError> {
        let mut consumed = 0usize;
        let mut written = 0usize;

        while self.pending_pos_ < self.pending_len_ {
            if written == tx.len() {
                return Ok((consumed, written));
            }
            tx[written] = self.pending_[self.pending_pos_];
            written += 1;
            self.pending_pos_ += 1;
        }

        for &byte in src {
            if written == tx.len() {
                break;
            }
            if let Some(escape) = escape_for_(byte) {
                if tx.len() - written >= escape.len() {
                    tx[written..written + escape.len()].copy_from_slice(&escape);
                    written += escape.len();
                    consumed += 1;
                } else {
                    self.pending_[..escape.len()].copy_from_slice(&escape);
                    self.pending_len_ = escape.len();
                    self.pending_pos_ = 0;
                    consumed += 1;
                    break;
                }
            } else if byte < 0x20 {
                return Err(EncodeFormatError {
                    kind_: JsonEncodeKind::InvalidString,
                    written_: written,
                });
            } else {
                tx[written] = byte;
                written += 1;
                consumed += 1;
            }
        }
        Ok((consumed, written))
    }
}

fn escape_for_(byte: u8) -> Option<[u8; 2]> {
    match byte {
        b'"' => Some(*b"\\\""),
        b'\\' => Some(*b"\\\\"),
        b'\n' => Some(*b"\\n"),
        b'\t' => Some(*b"\\t"),
        _ => None,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Open,
    Body,
    Escape,
    Done,
}

/// 解码 format 的进度。
pub(crate) enum StrScan {
    NeedMore { read: usize, needed: usize },
    Done { read: usize, sum: usize },
}

/// JSON 字符串解码的 format 状态。
pub(crate) struct DecodeFormat {
    stage_: StrStage,
    consumed_: usize,
    string_start_: usize,
    done_: bool,
}

impl DecodeFormat {
    pub(crate) fn new_() -> Self {
        DecodeFormat {
            stage_: StrStage::Open,
            consumed_: 0,
            string_start_: 0,
            done_: false,
        }
    }

    pub(crate) fn done_(&self) -> bool {
        self.done_
    }

    /// sink 路径：把反转义后的字节写进 `out`。
    pub(crate) fn read_str_into<A: Allocator>(
        &mut self,
        rx: &[u8],
        out: &mut Vec<u8, A>,
        base: usize,
    ) -> Result<StrScan, JsonDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                StrStage::Open => match rx.get(read) {
                    Some(&b'"') => {
                        read += 1;
                        self.stage_ = StrStage::Body;
                        self.string_start_ = base + self.consumed_ + read;
                    }
                    Some(_) => {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            read,
                            base + self.consumed_ + read,
                        ));
                    }
                    None => break,
                },
                StrStage::Body => match rx.get(read) {
                    Some(&b'"') => {
                        read += 1;
                        self.consumed_ += read;
                        self.stage_ = StrStage::Done;
                        self.done_ = true;
                        if let Err(err) = core::str::from_utf8(out) {
                            let invalid_abs = self.string_start_ + err.valid_up_to();
                            let feed_start = base + self.consumed_ - read;
                            let read_err = invalid_abs.saturating_sub(feed_start).min(read);
                            return Err(JsonDecodeError::new_(
                                JsonDecodeKind::InvalidSyntax,
                                read_err,
                                invalid_abs,
                            ));
                        }
                        return Ok(StrScan::Done {
                            read,
                            sum: base + self.consumed_,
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
                            base + self.consumed_ + read,
                        ));
                    }
                    Some(&byte) => {
                        out.push(byte);
                        read += 1;
                    }
                    None => break,
                },
                StrStage::Escape => match rx.get(read) {
                    Some(&byte) => {
                        let decoded = match byte {
                            b'"' => b'"',
                            b'\\' => b'\\',
                            b'n' => b'\n',
                            b't' => b'\t',
                            _ => {
                                return Err(JsonDecodeError::new_(
                                    JsonDecodeKind::UnsupportedEscape,
                                    read,
                                    base + self.consumed_ + read,
                                ));
                            }
                        };
                        out.push(decoded);
                        read += 1;
                        self.stage_ = StrStage::Body;
                    }
                    None => break,
                },
                StrStage::Done => {
                    self.consumed_ += read;
                    return Ok(StrScan::Done {
                        read,
                        sum: base + self.consumed_,
                    });
                }
            }
        }
        self.consumed_ += read;
        let needed = match self.stage_ {
            StrStage::Open | StrStage::Escape => 1,
            StrStage::Body => 0,
            StrStage::Done => 0,
        };
        Ok(StrScan::NeedMore { read, needed })
    }

    /// span 路径：要求整条无转义字符串在一次稳定切片里出现。
    pub(crate) fn read_str_span<'buf>(
        &self,
        rx: &'buf [u8],
        base: usize,
    ) -> Result<(&'buf str, usize), JsonDecodeError> {
        if rx.first() != Some(&b'"') {
            return Err(JsonDecodeError::new_(
                JsonDecodeKind::InvalidSyntax,
                0,
                base,
            ));
        }
        let mut index = 1usize;
        loop {
            match rx.get(index) {
                None => {
                    return Err(JsonDecodeError::new_(
                        JsonDecodeKind::UnexpectedEof,
                        rx.len(),
                        base + rx.len(),
                    ));
                }
                Some(&b'"') => {
                    let text = core::str::from_utf8(&rx[1..index]).map_err(|err| {
                        let invalid_abs = 1 + err.valid_up_to();
                        JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            invalid_abs,
                            base + invalid_abs,
                        )
                    })?;
                    return Ok((text, index + 1));
                }
                Some(&b'\\') => {
                    return Err(JsonDecodeError::new_(
                        JsonDecodeKind::UnsupportedEscape,
                        index,
                        base + index,
                    ));
                }
                Some(&byte) if byte < 0x20 => {
                    return Err(JsonDecodeError::new_(
                        JsonDecodeKind::InvalidSyntax,
                        index,
                        base + index,
                    ));
                }
                Some(_) => index += 1,
            }
        }
    }
}
