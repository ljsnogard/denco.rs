//! JSON 的 format-layer：标量/字符串/数组标点的字节表示与扫描。
//!
//! 这一层回答「JSON token 长什么样」：
//!
//! - 编码：字符串开闭引号/转义、十进制 `u64`、数组 `[`/`,`/`]`；输出写进
//!   调用方给的 `tx`；
//! - 解码 sink 路径：把反转义后的字符串字节写进 decoder 提供的
//!   `Vec<u8, A>`，`u64` 直接返回累积值；
//! - 解码 span 路径：在稳定输入里定位无转义字符串，返回 `&'buf str`。
//!
//! 它不拥有输出目标、不创建 arena、不接触 IO/驱动/同步异步。

use alloc::vec::Vec;
use core::alloc::Allocator;

use crate::error_::{JsonDecodeError, JsonDecodeKind, JsonEncodeKind};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

const POW10: [u64; 20] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
    100_000_000_000,
    1_000_000_000_000,
    10_000_000_000_000,
    100_000_000_000_000,
    1_000_000_000_000_000,
    10_000_000_000_000_000,
    100_000_000_000_000_000,
    1_000_000_000_000_000_000,
    10_000_000_000_000_000_000,
];

fn digits_len_(value: u64) -> u8 {
    let mut len = 1u8;
    let mut rest = value;
    while rest >= 10 {
        rest /= 10;
        len += 1;
    }
    len
}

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
    num_len_: u8,
    num_pos_: u8,
    pending_len_: usize,
    pending_pos_: usize,
    num_value_: u64,
}

impl EncodeFormat {
    pub(crate) fn new_() -> Self {
        EncodeFormat {
            pending_: [0u8; 6usize],
            num_len_: 1,
            num_pos_: 0,
            pending_len_: 0,
            pending_pos_: 0,
            num_value_: 0,
        }
    }

    /// 开始一个十进制 `u64` token。
    pub(crate) fn begin_u64(&mut self, value: u64) {
        self.num_value_ = value;
        self.num_len_ = digits_len_(value);
        self.num_pos_ = 0;
    }

    /// 继续写 `u64` token 的数字，返回本次写出的字节数。
    pub(crate) fn write_u64(&mut self, tx: &mut [u8]) -> usize {
        let mut written = 0usize;
        while (self.num_pos_ as usize) < (self.num_len_ as usize) && written < tx.len() {
            let exponent = self.num_len_ - 1 - self.num_pos_;
            let digit = (self.num_value_ / POW10[exponent as usize]) % 10;
            tx[written] = b'0' + digit as u8;
            written += 1;
            self.num_pos_ += 1;
        }
        written
    }

    pub(crate) fn u64_done_(&self) -> bool {
        self.num_pos_ == self.num_len_
    }

    pub(crate) fn u64_needed_(&self) -> usize {
        (self.num_len_ - self.num_pos_) as usize
    }

    /// 写出 JSON 数组的 `[`；返回写出字节数。
    pub(crate) fn write_array_open(&self, tx: &mut [u8]) -> usize {
        write_byte_(tx, b'[')
    }

    /// 写出 JSON 数组元素之间的 `,`；返回写出字节数。
    pub(crate) fn write_comma(&self, tx: &mut [u8]) -> usize {
        write_byte_(tx, b',')
    }

    /// 写出 JSON 数组的 `]`；返回写出字节数。
    pub(crate) fn write_array_close(&self, tx: &mut [u8]) -> usize {
        write_byte_(tx, b']')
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

fn write_byte_(tx: &mut [u8], byte: u8) -> usize {
    if tx.is_empty() {
        return 0;
    }
    tx[0] = byte;
    1
}

fn escape_for_(byte: u8) -> Option<[u8; 2]> {
    match byte {
        b'"' => Some(*b"\\\""),
        b'\\' => Some(*b"\\\\"),
        b'\n' => Some(*b"\\n"),
        b'\t' => Some(*b"\\t"),
        b'\r' => Some(*b"\\r"),
        0x08u8 => Some(*b"\\b"),
        0x0cu8 => Some(*b"\\f"),
        _ => None,
    }
}

/// 短转义（`\` 后单个字符）对应的解码字节；`\u` 与非法转义返回 `None`。
fn short_escape_(byte: u8) -> Option<u8> {
    match byte {
        b'"' => Some(b'"'),
        b'\\' => Some(b'\\'),
        b'/' => Some(b'/'),
        b'n' => Some(b'\n'),
        b't' => Some(b'\t'),
        b'r' => Some(b'\r'),
        b'b' => Some(0x08u8),
        b'f' => Some(0x0cu8),
        _ => None,
    }
}

/// 十六进制数字字符（大小写均可）的数值。
fn hex_value_(byte: u8) -> Option<u32> {
    match byte {
        b'0'..=b'9' => Some(u32::from(byte - b'0')),
        b'a'..=b'f' => Some(u32::from(byte - b'a') + 10u32),
        b'A'..=b'F' => Some(u32::from(byte - b'A') + 10u32),
        _ => None,
    }
}

/// 把一个 Unicode 标量以 UTF-8 追加到 `out`；非法标量返回 `false`。
fn push_scalar_<A: Allocator>(out: &mut Vec<u8, A>, scalar: u32) -> bool {
    let Some(character) = char::from_u32(scalar) else {
        return false;
    };
    let mut buffer = [0u8; 4usize];
    out.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
    true
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Open,
    Body,
    Escape,
    /// 正在收集 `\uXXXX` 的十六进制数字：已收 `digits_` 个、当前码点 `code_`。
    UnicodeHex {
        code_: u32,
        digits_: u8,
    },
    /// 已收到高位代理 `high_`，等待代理对第二个转义的 `\`。
    LowSurrogateSlash {
        high_: u32,
    },
    /// 已收到高位代理与 `\`，等待第二个转义的 `u`。
    LowSurrogateU {
        high_: u32,
    },
    /// 正在收集低位代理的十六进制数字（`high_` 是已收到的高位代理）。
    LowSurrogateHex {
        high_: u32,
        code_: u32,
        digits_: u8,
    },
    Done,
}

/// 解码 format 的进度。
pub(crate) enum StrScan {
    NeedMore { read: usize, needed: usize },
    Done { read: usize, sum: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NumStage {
    Start,
    Digits,
    Done,
}

/// `u64` 解码的 format 进度。
pub(crate) enum NumScan {
    NeedMore { read: usize, needed: usize },
    Done { read: usize, sum: usize },
}

/// JSON 字符串/数字解码的 format 状态。
pub(crate) struct DecodeFormat {
    stage_: StrStage,
    consumed_: usize,
    string_start_: usize,
    done_: bool,
    num_value_: u64,
    num_stage_: NumStage,
    num_consumed_: usize,
    num_done_: bool,
}

impl DecodeFormat {
    pub(crate) fn new_() -> Self {
        DecodeFormat {
            stage_: StrStage::Open,
            consumed_: 0,
            string_start_: 0,
            done_: false,
            num_value_: 0,
            num_stage_: NumStage::Start,
            num_consumed_: 0,
            num_done_: false,
        }
    }

    pub(crate) fn done_(&self) -> bool {
        self.done_
    }

    /// 读取 JSON 数组的 `[`；返回新游标。
    pub(crate) fn read_array_open(
        &self,
        rx: &[u8],
        index: usize,
        base: usize,
    ) -> Result<Option<usize>, JsonDecodeError> {
        match rx.get(index) {
            Some(&b'[') => Ok(Some(index + 1)),
            Some(_) => Err(JsonDecodeError::new_(
                JsonDecodeKind::InvalidSyntax,
                index,
                base + index,
            )),
            None => Ok(None),
        }
    }

    /// 读取 JSON 数组的 `]`；返回新游标。
    pub(crate) fn read_array_end(&self, rx: &[u8], index: usize) -> Option<usize> {
        if rx.get(index) == Some(&b']') {
            Some(index + 1)
        } else {
            None
        }
    }

    /// 读取 JSON 数组元素之间的 `,`；返回新游标。
    pub(crate) fn read_comma(&self, rx: &[u8], index: usize) -> Option<usize> {
        if rx.get(index) == Some(&b',') {
            Some(index + 1)
        } else {
            None
        }
    }

    pub(crate) fn num_done_(&self) -> bool {
        self.num_done_
    }

    pub(crate) fn num_value_(&self) -> u64 {
        self.num_value_
    }

    /// 读取一个十进制 `u64` token。
    pub(crate) fn read_u64(&mut self, rx: &[u8], base: usize) -> Result<NumScan, JsonDecodeError> {
        let mut read = 0usize;
        loop {
            match self.num_stage_ {
                NumStage::Start => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        self.num_stage_ = NumStage::Digits;
                    }
                    Some(_) => {
                        return Err(JsonDecodeError::new_(
                            JsonDecodeKind::InvalidSyntax,
                            read,
                            base + self.num_consumed_ + read,
                        ));
                    }
                    None => break,
                },
                NumStage::Digits => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        let digit = (byte - b'0') as u64;
                        let Some(next) = self
                            .num_value_
                            .checked_mul(10)
                            .and_then(|current| current.checked_add(digit))
                        else {
                            return Err(JsonDecodeError::new_(
                                JsonDecodeKind::NumberOverflow,
                                read,
                                base + self.num_consumed_ + read,
                            ));
                        };
                        self.num_value_ = next;
                        read += 1;
                    }
                    Some(_) => {
                        self.num_consumed_ += read;
                        self.num_stage_ = NumStage::Done;
                        self.num_done_ = true;
                        return Ok(NumScan::Done {
                            read,
                            sum: base + self.num_consumed_,
                        });
                    }
                    None => break,
                },
                NumStage::Done => {
                    self.num_consumed_ += read;
                    return Ok(NumScan::Done {
                        read,
                        sum: base + self.num_consumed_,
                    });
                }
            }
        }
        self.num_consumed_ += read;
        Ok(NumScan::NeedMore { read, needed: 1 })
    }

    /// 构造一个「当前窗口第 `read` 个字节」的解码错误。
    ///
    /// `read` 是本次 `feed` 内的相对下标，`sum` 是自解码开始以来的绝对偏移。
    fn error_at_(&self, kind: JsonDecodeKind, read: usize, base: usize) -> JsonDecodeError {
        JsonDecodeError::new_(kind, read, base + self.consumed_ + read)
    }

    /// 首个 `\uXXXX` 收满后按码点推进状态。
    ///
    /// 普通标量直接以 UTF-8 落码；高位代理进入代理对子状态；孤立低位代理报
    /// `InvalidSyntax`（不新增公开错误种类，复用既有 `InvalidSyntax`）。
    fn finish_unicode_<A: Allocator>(
        &mut self,
        code: u32,
        out: &mut Vec<u8, A>,
        read: usize,
        base: usize,
    ) -> Result<(), JsonDecodeError> {
        match code {
            0xD800u32..=0xDBFFu32 => {
                self.stage_ = StrStage::LowSurrogateSlash { high_: code };
                Ok(())
            }
            0xDC00u32..=0xDFFFu32 => Err(self.error_at_(JsonDecodeKind::InvalidSyntax, read, base)),
            _ => {
                if push_scalar_(out, code) {
                    self.stage_ = StrStage::Body;
                    Ok(())
                } else {
                    Err(self.error_at_(JsonDecodeKind::InvalidSyntax, read, base))
                }
            }
        }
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
                        if let Some(decoded) = short_escape_(byte) {
                            out.push(decoded);
                            read += 1;
                            self.stage_ = StrStage::Body;
                        } else if byte == b'u' {
                            read += 1;
                            self.stage_ = StrStage::UnicodeHex {
                                code_: 0u32,
                                digits_: 0u8,
                            };
                        } else {
                            return Err(self.error_at_(
                                JsonDecodeKind::UnsupportedEscape,
                                read,
                                base,
                            ));
                        }
                    }
                    None => break,
                },
                StrStage::UnicodeHex { code_, digits_ } => match rx.get(read) {
                    Some(&byte) => match hex_value_(byte) {
                        Some(value) => {
                            read += 1;
                            let code = (code_ << 4u32) | value;
                            if digits_ + 1u8 < 4u8 {
                                self.stage_ = StrStage::UnicodeHex {
                                    code_: code,
                                    digits_: digits_ + 1u8,
                                };
                            } else {
                                self.finish_unicode_(code, out, read - 1usize, base)?;
                            }
                        }
                        None => {
                            return Err(self.error_at_(JsonDecodeKind::InvalidSyntax, read, base));
                        }
                    },
                    None => break,
                },
                StrStage::LowSurrogateSlash { high_ } => match rx.get(read) {
                    Some(&b'\\') => {
                        read += 1;
                        self.stage_ = StrStage::LowSurrogateU { high_ };
                    }
                    Some(_) => {
                        return Err(self.error_at_(JsonDecodeKind::InvalidSyntax, read, base));
                    }
                    None => break,
                },
                StrStage::LowSurrogateU { high_ } => match rx.get(read) {
                    Some(&b'u') => {
                        read += 1;
                        self.stage_ = StrStage::LowSurrogateHex {
                            high_,
                            code_: 0u32,
                            digits_: 0u8,
                        };
                    }
                    Some(_) => {
                        return Err(self.error_at_(JsonDecodeKind::InvalidSyntax, read, base));
                    }
                    None => break,
                },
                StrStage::LowSurrogateHex {
                    high_,
                    code_,
                    digits_,
                } => match rx.get(read) {
                    Some(&byte) => match hex_value_(byte) {
                        Some(value) => {
                            read += 1;
                            let code = (code_ << 4u32) | value;
                            if digits_ + 1u8 < 4u8 {
                                self.stage_ = StrStage::LowSurrogateHex {
                                    high_,
                                    code_: code,
                                    digits_: digits_ + 1u8,
                                };
                            } else if (0xDC00u32..=0xDFFFu32).contains(&code) {
                                let scalar =
                                    0x1_0000u32 + ((high_ & 0x3FFu32) << 10u32) + (code & 0x3FFu32);
                                if push_scalar_(out, scalar) {
                                    self.stage_ = StrStage::Body;
                                } else {
                                    return Err(self.error_at_(
                                        JsonDecodeKind::InvalidSyntax,
                                        read - 1usize,
                                        base,
                                    ));
                                }
                            } else {
                                return Err(self.error_at_(
                                    JsonDecodeKind::InvalidSyntax,
                                    read - 1usize,
                                    base,
                                ));
                            }
                        }
                        None => {
                            return Err(self.error_at_(JsonDecodeKind::InvalidSyntax, read, base));
                        }
                    },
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
            StrStage::UnicodeHex { digits_, .. } => 4usize - usize::from(digits_),
            StrStage::LowSurrogateSlash { .. } | StrStage::LowSurrogateU { .. } => 1,
            StrStage::LowSurrogateHex { digits_, .. } => 4usize - usize::from(digits_),
            StrStage::Body | StrStage::Done => 0,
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
                        JsonDecodeKind::NotContiguous,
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
