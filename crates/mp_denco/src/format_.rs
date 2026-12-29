//! MessagePack 的 format-layer：标量/字符串/数组/二进制 token 的字节表示与扫描。
//!
//! 这一层回答「MessagePack token 长什么样」：fixstr/str8/str16/str32、
//! fixarray/array16/array32、bin8/16/32 的长度头，以及 `u64` 的
//! fixint/uint8/16/32/64 tag/payload。字符串提供 sink 与 span 两条解码路径。
//!
//! 它不拥有输出目标、不创建 arena、不接触 IO/驱动/同步异步。

use alloc::vec::Vec;
use core::alloc::Allocator;

use abs_denco::de::TrDecodeError;

use crate::{
    de::len_::{LenBytes, invalid_tag_, read_u8_, read_u16_, read_u32_, take_},
    error_::{MpDecodeError, MpDecodeKind, MpEncodeKind},
    tag_::{
        BITS_PER_BYTE, FIXARRAY_LEN_MASK, FIXARRAY_MAX_LEN, FIXINT_MAX, FIXSTR_LEN_MASK,
        FIXSTR_MAX_LEN, TAG_ARRAY16, TAG_ARRAY32, TAG_BIN8, TAG_BIN16, TAG_BIN32, TAG_FIXARRAY_MAX,
        TAG_FIXARRAY_MIN, TAG_FIXSTR_MAX, TAG_FIXSTR_MIN, TAG_LEN, TAG_STR8, TAG_STR16, TAG_STR32,
        TAG_UINT8, TAG_UINT16, TAG_UINT32, TAG_UINT64, WIDTH_0, WIDTH_1, WIDTH_2, WIDTH_4, WIDTH_8,
    },
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrKind {
    Fix,
    Str8,
    Str16,
    Str32,
}

impl StrKind {
    fn of_(len: u32) -> Self {
        if len <= FIXSTR_MAX_LEN {
            Self::Fix
        } else if len <= u8::MAX as u32 {
            Self::Str8
        } else if len <= u16::MAX as u32 {
            Self::Str16
        } else {
            Self::Str32
        }
    }

    fn header_len_(self) -> u8 {
        match self {
            Self::Fix => TAG_LEN,
            Self::Str8 => TAG_LEN + WIDTH_1,
            Self::Str16 => TAG_LEN + WIDTH_2,
            Self::Str32 => TAG_LEN + WIDTH_4,
        }
    }

    fn header_byte_(self, len: u32, pos: u8) -> u8 {
        match self {
            Self::Fix => TAG_FIXSTR_MIN | len as u8,
            Self::Str8 => {
                if pos == 0 {
                    TAG_STR8
                } else {
                    be_byte_(len, 0)
                }
            }
            Self::Str16 => {
                if pos == 0 {
                    TAG_STR16
                } else {
                    be_byte_(len, 2 - pos)
                }
            }
            Self::Str32 => {
                if pos == 0 {
                    TAG_STR32
                } else {
                    be_byte_(len, 4 - pos)
                }
            }
        }
    }
}

fn be_byte_(value: u32, pos: u8) -> u8 {
    (value >> (BITS_PER_BYTE * pos as u32)) as u8
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum U64Form {
    Fix,
    U8,
    U16,
    U32,
    U64,
}

impl U64Form {
    fn of_(value: u64) -> (Self, u8) {
        if value <= FIXINT_MAX as u64 {
            (Self::Fix, WIDTH_0)
        } else if value <= u8::MAX as u64 {
            (Self::U8, WIDTH_1)
        } else if value <= u16::MAX as u64 {
            (Self::U16, WIDTH_2)
        } else if value <= u32::MAX as u64 {
            (Self::U32, WIDTH_4)
        } else {
            (Self::U64, WIDTH_8)
        }
    }

    fn tag_(self) -> u8 {
        match self {
            Self::Fix => 0,
            Self::U8 => TAG_UINT8,
            Self::U16 => TAG_UINT16,
            Self::U32 => TAG_UINT32,
            Self::U64 => TAG_UINT64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayKind {
    Fix,
    Array16,
    Array32,
}

impl ArrayKind {
    fn of_(len: u32) -> Self {
        if len <= FIXARRAY_MAX_LEN {
            Self::Fix
        } else if len <= u16::MAX as u32 {
            Self::Array16
        } else {
            Self::Array32
        }
    }

    fn header_len_(self) -> u8 {
        match self {
            Self::Fix => TAG_LEN,
            Self::Array16 => TAG_LEN + WIDTH_2,
            Self::Array32 => TAG_LEN + WIDTH_4,
        }
    }

    fn header_byte_(self, len: u32, pos: u8) -> u8 {
        match self {
            Self::Fix => TAG_FIXARRAY_MIN | len as u8,
            Self::Array16 => {
                if pos == 0 {
                    TAG_ARRAY16
                } else {
                    be_byte_(len, 2 - pos)
                }
            }
            Self::Array32 => {
                if pos == 0 {
                    TAG_ARRAY32
                } else {
                    be_byte_(len, 4 - pos)
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinKind {
    Bin8,
    Bin16,
    Bin32,
}

impl BinKind {
    fn of_(len: u32) -> Self {
        if len <= u8::MAX as u32 {
            Self::Bin8
        } else if len <= u16::MAX as u32 {
            Self::Bin16
        } else {
            Self::Bin32
        }
    }

    fn header_len_(self) -> u8 {
        match self {
            Self::Bin8 => TAG_LEN + WIDTH_1,
            Self::Bin16 => TAG_LEN + WIDTH_2,
            Self::Bin32 => TAG_LEN + WIDTH_4,
        }
    }

    fn header_byte_(self, len: u32, pos: u8) -> u8 {
        match self {
            Self::Bin8 => {
                if pos == 0 {
                    TAG_BIN8
                } else {
                    be_byte_(len, 0)
                }
            }
            Self::Bin16 => {
                if pos == 0 {
                    TAG_BIN16
                } else {
                    be_byte_(len, 2 - pos)
                }
            }
            Self::Bin32 => {
                if pos == 0 {
                    TAG_BIN32
                } else {
                    be_byte_(len, 4 - pos)
                }
            }
        }
    }
}

/// MessagePack `str`/`array`/`bin` 编码的 format 状态。
pub(crate) struct EncodeFormat {
    len_: u32,
    kind_: StrKind,
    header_pos_: u8,
    error_: Option<MpEncodeKind>,
    u64_value_: u64,
    u64_form_: U64Form,
    u64_width_: u8,
    u64_written_: u8,
    arr_len_: u32,
    arr_kind_: ArrayKind,
    arr_header_pos_: u8,
    arr_error_: Option<MpEncodeKind>,
    bin_len_: u32,
    bin_kind_: BinKind,
    bin_header_pos_: u8,
    bin_error_: Option<MpEncodeKind>,
}

impl EncodeFormat {
    pub(crate) fn new_() -> Self {
        EncodeFormat {
            len_: 0,
            kind_: StrKind::Fix,
            header_pos_: 0,
            error_: None,
            u64_value_: 0,
            u64_form_: U64Form::Fix,
            u64_width_: WIDTH_0,
            u64_written_: 0,
            arr_len_: 0,
            arr_kind_: ArrayKind::Fix,
            arr_header_pos_: 0,
            arr_error_: None,
            bin_len_: 0,
            bin_kind_: BinKind::Bin8,
            bin_header_pos_: 0,
            bin_error_: None,
        }
    }

    /// 开始一个 `bin` token；长度超出 32 位时记录错误。
    pub(crate) fn begin_bin(&mut self, len: usize) -> Result<(), MpEncodeKind> {
        match u32::try_from(len) {
            Ok(len) => {
                self.bin_len_ = len;
                self.bin_kind_ = BinKind::of_(len);
                self.bin_header_pos_ = 0;
                self.bin_error_ = None;
                Ok(())
            }
            Err(_) => {
                self.bin_error_ = Some(MpEncodeKind::LengthOverflow);
                Err(MpEncodeKind::LengthOverflow)
            }
        }
    }

    pub(crate) fn bin_error_(&self) -> Option<MpEncodeKind> {
        self.bin_error_
    }

    pub(crate) fn bin_header_done_(&self) -> bool {
        self.bin_header_pos_ == self.bin_kind_.header_len_()
    }

    pub(crate) fn bin_header_needed_(&self) -> usize {
        (self.bin_kind_.header_len_() - self.bin_header_pos_) as usize
    }

    pub(crate) fn write_bin_header(&mut self, tx: &mut [u8]) -> usize {
        let mut written = 0usize;
        while self.bin_header_pos_ < self.bin_kind_.header_len_() && written < tx.len() {
            tx[written] = self
                .bin_kind_
                .header_byte_(self.bin_len_, self.bin_header_pos_);
            written += 1;
            self.bin_header_pos_ += 1;
        }
        written
    }

    /// 开始一个 `array` token；长度超出 32 位时记录错误。
    pub(crate) fn begin_array(&mut self, len: usize) -> Result<(), MpEncodeKind> {
        match u32::try_from(len) {
            Ok(len) => {
                self.arr_len_ = len;
                self.arr_kind_ = ArrayKind::of_(len);
                self.arr_header_pos_ = 0;
                self.arr_error_ = None;
                Ok(())
            }
            Err(_) => {
                self.arr_error_ = Some(MpEncodeKind::LengthOverflow);
                Err(MpEncodeKind::LengthOverflow)
            }
        }
    }

    pub(crate) fn array_error_(&self) -> Option<MpEncodeKind> {
        self.arr_error_
    }

    pub(crate) fn array_header_done_(&self) -> bool {
        self.arr_header_pos_ == self.arr_kind_.header_len_()
    }

    pub(crate) fn array_header_needed_(&self) -> usize {
        (self.arr_kind_.header_len_() - self.arr_header_pos_) as usize
    }

    pub(crate) fn write_array_header(&mut self, tx: &mut [u8]) -> usize {
        let mut written = 0usize;
        while self.arr_header_pos_ < self.arr_kind_.header_len_() && written < tx.len() {
            tx[written] = self
                .arr_kind_
                .header_byte_(self.arr_len_, self.arr_header_pos_);
            written += 1;
            self.arr_header_pos_ += 1;
        }
        written
    }

    /// 开始一个 `u64` token，选择 fixint/uint8/uint16/uint32/uint64。
    pub(crate) fn begin_u64(&mut self, value: u64) {
        let (form, width) = U64Form::of_(value);
        self.u64_value_ = value;
        self.u64_form_ = form;
        self.u64_width_ = width;
        self.u64_written_ = 0;
    }

    /// 继续写 `u64` token，返回本次写出的字节数。
    pub(crate) fn write_u64(&mut self, tx: &mut [u8]) -> usize {
        let total = TAG_LEN as usize + self.u64_width_ as usize;
        let mut written = 0usize;
        if self.u64_written_ == 0 {
            if tx.is_empty() {
                return 0;
            }
            tx[0] = if self.u64_form_ == U64Form::Fix {
                self.u64_value_ as u8
            } else {
                self.u64_form_.tag_()
            };
            written = TAG_LEN as usize;
            self.u64_written_ = TAG_LEN;
        }
        while (self.u64_written_ as usize) < total && written < tx.len() {
            let payload_pos = self.u64_written_ as usize - TAG_LEN as usize;
            let shift = BITS_PER_BYTE * (self.u64_width_ as u32 - 1 - payload_pos as u32);
            tx[written] = (self.u64_value_ >> shift) as u8;
            written += 1;
            self.u64_written_ += 1;
        }
        written
    }

    pub(crate) fn u64_done_(&self) -> bool {
        self.u64_written_ as usize == TAG_LEN as usize + self.u64_width_ as usize
    }

    pub(crate) fn u64_needed_(&self) -> usize {
        TAG_LEN as usize + self.u64_width_ as usize - self.u64_written_ as usize
    }

    /// 开始一个 `str` token；长度超出 32 位时记录错误。
    pub(crate) fn begin_str(&mut self, len: usize) -> Result<(), MpEncodeKind> {
        match u32::try_from(len) {
            Ok(len) => {
                self.len_ = len;
                self.kind_ = StrKind::of_(len);
                self.header_pos_ = 0;
                self.error_ = None;
                Ok(())
            }
            Err(_) => {
                self.error_ = Some(MpEncodeKind::LengthOverflow);
                Err(MpEncodeKind::LengthOverflow)
            }
        }
    }

    pub(crate) fn error_(&self) -> Option<MpEncodeKind> {
        self.error_
    }

    /// 已写完长度头后返回 `true`。
    pub(crate) fn header_done_(&self) -> bool {
        self.header_pos_ == self.kind_.header_len_()
    }

    /// 还差多少字节写完长度头。
    pub(crate) fn header_needed_(&self) -> usize {
        (self.kind_.header_len_() - self.header_pos_) as usize
    }

    /// 继续写长度头，返回本次写出的字节数。
    pub(crate) fn write_header(&mut self, tx: &mut [u8]) -> usize {
        let mut written = 0usize;
        while self.header_pos_ < self.kind_.header_len_() && written < tx.len() {
            tx[written] = self.kind_.header_byte_(self.len_, self.header_pos_);
            written += 1;
            self.header_pos_ += 1;
        }
        written
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Body,
    Done,
}

/// 解码 format 的进度。
pub(crate) enum StrScan {
    NeedMore { read: usize, needed: usize },
    Done { read: usize, sum: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NumStage {
    Tag,
    Payload { width_: u8, pos_: u8 },
    Done,
}

/// `u64` 解码的 format 进度。
pub(crate) enum NumScan {
    NeedMore { read: usize, needed: usize },
    Done { read: usize, sum: usize },
}

fn span_error_(err: MpDecodeError, base: usize) -> MpDecodeError {
    if err.kind() == MpDecodeKind::UnexpectedEof {
        MpDecodeError::new_(MpDecodeKind::NotContiguous, err.read(), base + err.read())
    } else {
        err.rebase_(0, base)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Body,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayHeaderStage {
    Tag,
    Header { kind_: LenBytes, pos_: u8 },
    Done,
}

/// `array` 长度头解码的 format 进度。
pub(crate) enum ArrayHeaderScan {
    NeedMore { read: usize, needed: usize },
    Done { len: u32, read: usize, sum: usize },
}

/// MessagePack `str`/`u64`/`array` 解码的 format 状态。
pub(crate) struct DecodeFormat {
    stage_: StrStage,
    len_: u32,
    remaining_: usize,
    consumed_: usize,
    string_start_: usize,
    done_: bool,
    num_value_: u64,
    num_stage_: NumStage,
    num_consumed_: usize,
    num_done_: bool,
    arr_stage_: ArrayHeaderStage,
    arr_len_: u32,
    arr_consumed_: usize,
    bin_stage_: BinStage,
    bin_len_: u32,
    bin_remaining_: usize,
    bin_consumed_: usize,
}

impl DecodeFormat {
    pub(crate) fn new_() -> Self {
        DecodeFormat {
            stage_: StrStage::Tag,
            len_: 0,
            remaining_: 0,
            consumed_: 0,
            string_start_: 0,
            done_: false,
            num_value_: 0,
            num_stage_: NumStage::Tag,
            num_consumed_: 0,
            num_done_: false,
            arr_stage_: ArrayHeaderStage::Tag,
            arr_len_: 0,
            arr_consumed_: 0,
            bin_stage_: BinStage::Tag,
            bin_len_: 0,
            bin_remaining_: 0,
            bin_consumed_: 0,
        }
    }

    pub(crate) fn done_(&self) -> bool {
        self.done_
    }

    pub(crate) fn num_done_(&self) -> bool {
        self.num_done_
    }

    pub(crate) fn num_value_(&self) -> u64 {
        self.num_value_
    }

    pub(crate) fn bin_done_(&self) -> bool {
        self.bin_stage_ == BinStage::Done
    }

    /// sink 路径：读取 `bin` 的长度头/body，写入 `out`。
    pub(crate) fn read_bin_into<A: Allocator>(
        &mut self,
        rx: &[u8],
        out: &mut Vec<u8, A>,
        base: usize,
    ) -> Result<StrScan, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.bin_stage_ {
                BinStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_BIN8 => {
                            self.bin_stage_ = BinStage::Header {
                                kind_: LenBytes::One,
                                pos_: 0,
                            };
                        }
                        TAG_BIN16 => {
                            self.bin_stage_ = BinStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_BIN32 => {
                            self.bin_stage_ = BinStage::Header {
                                kind_: LenBytes::Four,
                                pos_: 0,
                            };
                        }
                        _ => {
                            let tag_pos = read - TAG_LEN as usize;
                            return Err(invalid_tag_(tag_pos, base + self.bin_consumed_ + tag_pos));
                        }
                    }
                }
                BinStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        self.bin_len_ = (self.bin_len_ << BITS_PER_BYTE) | byte as u32;
                        read += 1;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        self.bin_remaining_ = self.bin_len_ as usize;
                        self.bin_stage_ = BinStage::Body;
                        if self.bin_remaining_ == 0 {
                            self.bin_stage_ = BinStage::Done;
                            self.bin_consumed_ += read;
                            return Ok(StrScan::Done {
                                read,
                                sum: base + self.bin_consumed_,
                            });
                        }
                    } else {
                        self.bin_stage_ = BinStage::Header { kind_, pos_: pos };
                        self.bin_consumed_ += read;
                        return Ok(StrScan::NeedMore { read, needed: 1 });
                    }
                }
                BinStage::Body => {
                    let take = core::cmp::min(self.bin_remaining_, rx.len() - read);
                    out.extend_from_slice(&rx[read..read + take]);
                    self.bin_remaining_ -= take;
                    read += take;
                    if self.bin_remaining_ == 0 {
                        self.bin_stage_ = BinStage::Done;
                        self.bin_consumed_ += read;
                        return Ok(StrScan::Done {
                            read,
                            sum: base + self.bin_consumed_,
                        });
                    }
                    self.bin_consumed_ += read;
                    return Ok(StrScan::NeedMore {
                        read,
                        needed: self.bin_remaining_,
                    });
                }
                BinStage::Done => {
                    self.bin_consumed_ += read;
                    return Ok(StrScan::Done {
                        read,
                        sum: base + self.bin_consumed_,
                    });
                }
            }
        }
        self.bin_consumed_ += read;
        Ok(StrScan::NeedMore { read, needed: 1 })
    }

    /// 读取 `array` 长度头；只消费长度头，不消费元素。
    pub(crate) fn read_array_header(
        &mut self,
        rx: &[u8],
        base: usize,
    ) -> Result<ArrayHeaderScan, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.arr_stage_ {
                ArrayHeaderStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    read += TAG_LEN as usize;
                    match tag {
                        TAG_FIXARRAY_MIN..=TAG_FIXARRAY_MAX => {
                            self.arr_len_ = (tag & FIXARRAY_LEN_MASK) as u32;
                            self.arr_consumed_ += read;
                            self.arr_stage_ = ArrayHeaderStage::Done;
                            return Ok(ArrayHeaderScan::Done {
                                len: self.arr_len_,
                                read,
                                sum: base + self.arr_consumed_,
                            });
                        }
                        TAG_ARRAY16 => {
                            self.arr_stage_ = ArrayHeaderStage::Header {
                                kind_: LenBytes::Two,
                                pos_: 0,
                            };
                        }
                        TAG_ARRAY32 => {
                            self.arr_stage_ = ArrayHeaderStage::Header {
                                kind_: LenBytes::Four,
                                pos_: 0,
                            };
                        }
                        _ => {
                            let tag_pos = read - TAG_LEN as usize;
                            return Err(invalid_tag_(tag_pos, base + self.arr_consumed_ + tag_pos));
                        }
                    }
                }
                ArrayHeaderStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        self.arr_len_ = (self.arr_len_ << BITS_PER_BYTE) | byte as u32;
                        read += 1;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        self.arr_consumed_ += read;
                        self.arr_stage_ = ArrayHeaderStage::Done;
                        return Ok(ArrayHeaderScan::Done {
                            len: self.arr_len_,
                            read,
                            sum: base + self.arr_consumed_,
                        });
                    }
                    self.arr_stage_ = ArrayHeaderStage::Header { kind_, pos_: pos };
                    self.arr_consumed_ += read;
                    return Ok(ArrayHeaderScan::NeedMore { read, needed: 1 });
                }
                ArrayHeaderStage::Done => {
                    self.arr_consumed_ += read;
                    return Ok(ArrayHeaderScan::Done {
                        len: self.arr_len_,
                        read,
                        sum: base + self.arr_consumed_,
                    });
                }
            }
        }
        self.arr_consumed_ += read;
        Ok(ArrayHeaderScan::NeedMore { read, needed: 1 })
    }

    /// 读取一个 MessagePack 无符号整数 token。
    pub(crate) fn read_u64(&mut self, rx: &[u8], base: usize) -> Result<NumScan, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.num_stage_ {
                NumStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    match tag {
                        tag if tag <= FIXINT_MAX => {
                            self.num_value_ = tag as u64;
                            read += TAG_LEN as usize;
                            self.num_consumed_ += read;
                            self.num_stage_ = NumStage::Done;
                            self.num_done_ = true;
                            return Ok(NumScan::Done {
                                read,
                                sum: base + self.num_consumed_,
                            });
                        }
                        TAG_UINT8 => {
                            read += TAG_LEN as usize;
                            self.num_stage_ = NumStage::Payload {
                                width_: WIDTH_1,
                                pos_: 0,
                            };
                        }
                        TAG_UINT16 => {
                            read += TAG_LEN as usize;
                            self.num_stage_ = NumStage::Payload {
                                width_: WIDTH_2,
                                pos_: 0,
                            };
                        }
                        TAG_UINT32 => {
                            read += TAG_LEN as usize;
                            self.num_stage_ = NumStage::Payload {
                                width_: WIDTH_4,
                                pos_: 0,
                            };
                        }
                        TAG_UINT64 => {
                            read += TAG_LEN as usize;
                            self.num_stage_ = NumStage::Payload {
                                width_: WIDTH_8,
                                pos_: 0,
                            };
                        }
                        _ => {
                            return Err(invalid_tag_(read, base + self.num_consumed_ + read));
                        }
                    }
                }
                NumStage::Payload { width_, pos_ } => {
                    let mut pos = pos_;
                    while pos < width_ {
                        let Some(&byte) = rx.get(read) else { break };
                        self.num_value_ = (self.num_value_ << BITS_PER_BYTE) | byte as u64;
                        pos += 1;
                        read += TAG_LEN as usize;
                    }
                    if pos == width_ {
                        self.num_consumed_ += read;
                        self.num_stage_ = NumStage::Done;
                        self.num_done_ = true;
                        return Ok(NumScan::Done {
                            read,
                            sum: base + self.num_consumed_,
                        });
                    }
                    self.num_stage_ = NumStage::Payload { width_, pos_: pos };
                    self.num_consumed_ += read;
                    return Ok(NumScan::NeedMore {
                        read,
                        needed: (width_ - pos) as usize,
                    });
                }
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

    /// sink 路径：把 body 字节写进 `out`，完成时校验 UTF-8。
    pub(crate) fn read_str_into<A: Allocator>(
        &mut self,
        rx: &[u8],
        out: &mut Vec<u8, A>,
        base: usize,
    ) -> Result<StrScan, MpDecodeError> {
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
                            self.string_start_ = base + self.consumed_ + read;
                            self.stage_ = StrStage::Body;
                            if self.remaining_ == 0 {
                                return self.finish_body_(read, base, &out[..]);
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
                        _ => {
                            let tag_pos = read - TAG_LEN as usize;
                            return Err(invalid_tag_(tag_pos, base + self.consumed_ + tag_pos));
                        }
                    }
                }
                StrStage::Header { kind_, pos_ } => {
                    let mut pos = pos_;
                    while pos < kind_.count_() {
                        let Some(&byte) = rx.get(read) else { break };
                        self.len_ = (self.len_ << BITS_PER_BYTE) | byte as u32;
                        read += 1;
                        pos += 1;
                    }
                    if pos == kind_.count_() {
                        self.remaining_ = self.len_ as usize;
                        self.string_start_ = base + self.consumed_ + read;
                        self.stage_ = StrStage::Body;
                        if self.remaining_ == 0 {
                            return self.finish_body_(read, base, &out[..]);
                        }
                    } else {
                        self.stage_ = StrStage::Header { kind_, pos_: pos };
                        self.consumed_ += read;
                        return Ok(StrScan::NeedMore { read, needed: 1 });
                    }
                }
                StrStage::Body => {
                    let take = core::cmp::min(self.remaining_, rx.len() - read);
                    out.extend_from_slice(&rx[read..read + take]);
                    self.remaining_ -= take;
                    read += take;
                    if self.remaining_ == 0 {
                        return self.finish_body_(read, base, &out[..]);
                    }
                    self.consumed_ += read;
                    return Ok(StrScan::NeedMore {
                        read,
                        needed: self.remaining_,
                    });
                }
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
        Ok(StrScan::NeedMore { read, needed: 1 })
    }

    fn finish_body_(
        &mut self,
        read: usize,
        base: usize,
        out: &[u8],
    ) -> Result<StrScan, MpDecodeError> {
        let feed_start = base + self.consumed_;
        self.consumed_ += read;
        let sum = base + self.consumed_;
        self.stage_ = StrStage::Done;
        self.done_ = true;
        if let Err(err) = core::str::from_utf8(out) {
            let invalid_abs = self.string_start_ + err.valid_up_to();
            let read_err = invalid_abs.saturating_sub(feed_start).min(read);
            return Err(MpDecodeError::new_(
                MpDecodeKind::InvalidUtf8,
                read_err,
                invalid_abs,
            ));
        }
        Ok(StrScan::Done { read, sum })
    }

    /// span 路径：要求整条 `str` 在一次稳定切片里出现。
    pub(crate) fn read_str_span<'buf>(
        &self,
        rx: &'buf [u8],
        base: usize,
    ) -> Result<(&'buf str, usize), MpDecodeError> {
        let tag = *rx
            .first()
            .ok_or_else(|| MpDecodeError::new_(MpDecodeKind::NotContiguous, 0, base))?;
        let (len, content_start) = match tag {
            TAG_FIXSTR_MIN..=TAG_FIXSTR_MAX => ((tag & FIXSTR_LEN_MASK) as usize, TAG_LEN as usize),
            TAG_STR8 => {
                let (next, len) = read_u8_(rx, 1).map_err(|err| span_error_(err, base))?;
                (len as usize, next)
            }
            TAG_STR16 => {
                let (next, len) = read_u16_(rx, 1).map_err(|err| span_error_(err, base))?;
                (len as usize, next)
            }
            TAG_STR32 => {
                let (next, len) = read_u32_(rx, 1).map_err(|err| span_error_(err, base))?;
                (len as usize, next)
            }
            _ => return Err(invalid_tag_(0, base)),
        };
        let end = take_(rx, content_start, len).map_err(|err| span_error_(err, base))?;
        let text = core::str::from_utf8(&rx[content_start..end]).map_err(|err| {
            let invalid_abs = content_start + err.valid_up_to();
            MpDecodeError::new_(MpDecodeKind::InvalidUtf8, invalid_abs, base + invalid_abs)
        })?;
        Ok((text, end))
    }
}
