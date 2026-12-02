//! MessagePack 基础类型编码器。
//!
//! 每个类型有自己的状态机；容器只持有子状态机和游标，不预生成整个值。
//! `u64` 的 tag/payload 按位计算，`str`/`bin` 直接对着值切片写出，数组由父状态
//! 反复调用子 `u64` 状态机的 `feed` 推进。

use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};

use crate::{
    error_::{MpEncodeError, MpEncodeKind},
    tag_::{
        BITS_PER_BYTE, FIXARRAY_MAX_LEN, FIXINT_MAX, FIXSTR_MAX_LEN, SHIFT_16, SHIFT_24,
        SHIFT_8, TAG_ARRAY16, TAG_ARRAY32, TAG_BIN16, TAG_BIN32, TAG_BIN8,
        TAG_FIXARRAY_MIN, TAG_FIXSTR_MIN, TAG_LEN, TAG_STR16, TAG_STR32, TAG_STR8,
        TAG_UINT16, TAG_UINT32, TAG_UINT64, TAG_UINT8, WIDTH_0, WIDTH_1, WIDTH_2, WIDTH_4,
        WIDTH_8,
    },
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// u64
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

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

/// `u64` 的 MessagePack 编码器。
pub struct MpU64Encoder {
    state_: MpU64EncodeState,
}

impl MpU64Encoder {
    /// 构造一个 `u64` 编码器。
    pub fn new(value: u64) -> Self {
        MpU64Encoder {
            state_: MpU64EncodeState::new_(value),
        }
    }
}

/// [`MpU64Encoder`] 持有的编码状态。
///
/// 不保存 payload 字节；`feed` 按 tag 宽度从 `value_` 右移取字节。
pub struct MpU64EncodeState {
    value_: u64,
    form_: U64Form,
    width_: u8,
    written_: u8,
}

impl MpU64EncodeState {
    fn new_(value: u64) -> Self {
        let (form, width) = U64Form::of_(value);
        MpU64EncodeState {
            value_: value,
            form_: form,
            width_: width,
            written_: 0,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        let total = TAG_LEN as usize + self.width_ as usize;
        let mut written = 0usize;
        if self.written_ == 0 {
            if tx.is_empty() {
                return Ok(EncodeMachineStatus::Progress {
                    written: 0,
                    needed: total,
                });
            }
            tx[0] = if self.form_ == U64Form::Fix {
                self.value_ as u8
            } else {
                self.form_.tag_()
            };
            written = TAG_LEN as usize;
            self.written_ = TAG_LEN;
        }
        while (self.written_ as usize) < total && written < tx.len() {
            let payload_pos = self.written_ as usize - TAG_LEN as usize;
            let shift = BITS_PER_BYTE * (self.width_ as u32 - 1 - payload_pos as u32);
            tx[written] = (self.value_ >> shift) as u8;
            written += 1;
            self.written_ += 1;
        }
        if self.written_ as usize == total {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: total,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: total - self.written_ as usize,
            })
        }
    }
}

impl TrEncodeMachine for &mut MpU64EncodeState {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        (*self).feed_(tx)
    }
}

impl TrEncoder<u64> for MpU64Encoder {
    type Error = MpEncodeError;
    type Machine<'a> = &'a mut MpU64EncodeState where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 头部公共工具
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn checked_len_(len: usize) -> Result<u32, MpEncodeKind> {
    u32::try_from(len).map_err(|_| MpEncodeKind::LengthOverflow)
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// str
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
                    len as u8
                }
            }
            Self::Str16 => match pos {
                0 => TAG_STR16,
                1 => (len >> SHIFT_8) as u8,
                _ => len as u8,
            },
            Self::Str32 => match pos {
                0 => TAG_STR32,
                1 => (len >> SHIFT_24) as u8,
                2 => (len >> SHIFT_16) as u8,
                3 => (len >> SHIFT_8) as u8,
                _ => len as u8,
            },
        }
    }
}

/// `str` 的 MessagePack 编码器。
pub struct MpStrEncoder<'v> {
    state_: MpStrEncodeState<'v>,
}

impl<'v> MpStrEncoder<'v> {
    /// 构造一个字符串编码器。
    pub fn new(value: &'v str) -> Self {
        MpStrEncoder {
            state_: MpStrEncodeState::new_(value.as_bytes()),
        }
    }
}

/// [`MpStrEncoder`] 持有的编码状态。
///
/// 不保存字符串字节；`feed` 直接把 `value_` 的切片写进 `tx`。
pub struct MpStrEncodeState<'v> {
    value_: &'v [u8],
    len_: u32,
    kind_: StrKind,
    header_pos_: u8,
    body_pos_: usize,
    error_: Option<MpEncodeKind>,
    total_: usize,
}

impl<'v> MpStrEncodeState<'v> {
    fn new_(value: &'v [u8]) -> Self {
        match checked_len_(value.len()) {
            Ok(len) => MpStrEncodeState {
                value_: value,
                len_: len,
                kind_: StrKind::of_(len),
                header_pos_: 0,
                body_pos_: 0,
                error_: None,
                total_: 0,
            },
            Err(kind) => MpStrEncodeState {
                value_: value,
                len_: 0,
                kind_: StrKind::Fix,
                header_pos_: 0,
                body_pos_: 0,
                error_: Some(kind),
                total_: 0,
            },
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        if let Some(kind) = self.error_ {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let mut written = 0usize;
        loop {
            if self.header_pos_ < self.kind_.header_len_() {
                if written == tx.len() {
                    break;
                }
                tx[written] = self.kind_.header_byte_(self.len_, self.header_pos_);
                written += 1;
                self.header_pos_ += 1;
                continue;
            }
            let remaining = self.value_.len() - self.body_pos_;
            if remaining == 0 {
                self.total_ += written;
                return Ok(EncodeMachineStatus::Success {
                    written,
                    sum: self.total_,
                });
            }
            if written == tx.len() {
                break;
            }
            let take = core::cmp::min(remaining, tx.len() - written);
            tx[written..written + take]
                .copy_from_slice(&self.value_[self.body_pos_..self.body_pos_ + take]);
            written += take;
            self.body_pos_ += take;
        }
        self.total_ += written;
        Ok(EncodeMachineStatus::Progress {
            written,
            needed: 1,
        })
    }
}

impl<'v> TrEncodeMachine for &mut MpStrEncodeState<'v> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        (*self).feed_(tx)
    }
}

impl<'v> TrEncoder<str> for MpStrEncoder<'v> {
    type Error = MpEncodeError;
    type Machine<'a> = &'a mut MpStrEncodeState<'v> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u8]（bin）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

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
                    len as u8
                }
            }
            Self::Bin16 => match pos {
                0 => TAG_BIN16,
                1 => (len >> SHIFT_8) as u8,
                _ => len as u8,
            },
            Self::Bin32 => match pos {
                0 => TAG_BIN32,
                1 => (len >> SHIFT_24) as u8,
                2 => (len >> SHIFT_16) as u8,
                3 => (len >> SHIFT_8) as u8,
                _ => len as u8,
            },
        }
    }
}

/// `[u8]` 的 MessagePack `bin` 编码器。
pub struct MpBytesEncoder<'v> {
    state_: MpBytesEncodeState<'v>,
}

impl<'v> MpBytesEncoder<'v> {
    /// 构造一个 `bin` 编码器。
    pub fn new(value: &'v [u8]) -> Self {
        MpBytesEncoder {
            state_: MpBytesEncodeState::new_(value),
        }
    }
}

/// [`MpBytesEncoder`] 持有的编码状态。
pub struct MpBytesEncodeState<'v> {
    value_: &'v [u8],
    len_: u32,
    kind_: BinKind,
    header_pos_: u8,
    body_pos_: usize,
    error_: Option<MpEncodeKind>,
    total_: usize,
}

impl<'v> MpBytesEncodeState<'v> {
    fn new_(value: &'v [u8]) -> Self {
        match checked_len_(value.len()) {
            Ok(len) => MpBytesEncodeState {
                value_: value,
                len_: len,
                kind_: BinKind::of_(len),
                header_pos_: 0,
                body_pos_: 0,
                error_: None,
                total_: 0,
            },
            Err(kind) => MpBytesEncodeState {
                value_: value,
                len_: 0,
                kind_: BinKind::Bin8,
                header_pos_: 0,
                body_pos_: 0,
                error_: Some(kind),
                total_: 0,
            },
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        if let Some(kind) = self.error_ {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let mut written = 0usize;
        loop {
            if self.header_pos_ < self.kind_.header_len_() {
                if written == tx.len() {
                    break;
                }
                tx[written] = self.kind_.header_byte_(self.len_, self.header_pos_);
                written += 1;
                self.header_pos_ += 1;
                continue;
            }
            let remaining = self.value_.len() - self.body_pos_;
            if remaining == 0 {
                self.total_ += written;
                return Ok(EncodeMachineStatus::Success {
                    written,
                    sum: self.total_,
                });
            }
            if written == tx.len() {
                break;
            }
            let take = core::cmp::min(remaining, tx.len() - written);
            tx[written..written + take]
                .copy_from_slice(&self.value_[self.body_pos_..self.body_pos_ + take]);
            written += take;
            self.body_pos_ += take;
        }
        self.total_ += written;
        Ok(EncodeMachineStatus::Progress {
            written,
            needed: 1,
        })
    }
}

impl<'v> TrEncodeMachine for &mut MpBytesEncodeState<'v> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        (*self).feed_(tx)
    }
}

impl<'v> TrEncoder<[u8]> for MpBytesEncoder<'v> {
    type Error = MpEncodeError;
    type Machine<'a> = &'a mut MpBytesEncodeState<'v> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// [u64]（array）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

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
            Self::Array16 => match pos {
                0 => TAG_ARRAY16,
                1 => (len >> SHIFT_8) as u8,
                _ => len as u8,
            },
            Self::Array32 => match pos {
                0 => TAG_ARRAY32,
                1 => (len >> SHIFT_24) as u8,
                2 => (len >> SHIFT_16) as u8,
                3 => (len >> SHIFT_8) as u8,
                _ => len as u8,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrayStage {
    Header,
    Element,
    Done,
}

/// `[u64]` 的 MessagePack `array` 编码器。
pub struct MpVecU64Encoder<'v> {
    state_: MpVecU64EncodeState<'v>,
}

impl<'v> MpVecU64Encoder<'v> {
    /// 构造一个 `array` 编码器。
    pub fn new(value: &'v [u64]) -> Self {
        MpVecU64Encoder {
            state_: MpVecU64EncodeState::new_(value),
        }
    }
}

/// [`MpVecU64Encoder`] 持有的编码状态。
pub struct MpVecU64EncodeState<'v> {
    values_: &'v [u64],
    len_: u32,
    kind_: ArrayKind,
    header_pos_: u8,
    index_: usize,
    stage_: ArrayStage,
    child_: Option<MpU64EncodeState>,
    error_: Option<MpEncodeKind>,
    total_: usize,
}

impl<'v> MpVecU64EncodeState<'v> {
    fn new_(values: &'v [u64]) -> Self {
        match checked_len_(values.len()) {
            Ok(len) => MpVecU64EncodeState {
                values_: values,
                len_: len,
                kind_: ArrayKind::of_(len),
                header_pos_: 0,
                index_: 0,
                stage_: ArrayStage::Header,
                child_: None,
                error_: None,
                total_: 0,
            },
            Err(kind) => MpVecU64EncodeState {
                values_: values,
                len_: 0,
                kind_: ArrayKind::Fix,
                header_pos_: 0,
                index_: 0,
                stage_: ArrayStage::Header,
                child_: None,
                error_: Some(kind),
                total_: 0,
            },
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        if let Some(kind) = self.error_ {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let mut written = 0usize;
        loop {
            if self.stage_ == ArrayStage::Header {
                if self.header_pos_ < self.kind_.header_len_() {
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = self.kind_.header_byte_(self.len_, self.header_pos_);
                    written += 1;
                    self.header_pos_ += 1;
                }
                if self.header_pos_ == self.kind_.header_len_() {
                    self.stage_ = if self.len_ == 0 {
                        ArrayStage::Done
                    } else {
                        ArrayStage::Element
                    };
                }
                continue;
            }
            match self.stage_ {
                ArrayStage::Header => continue,
                ArrayStage::Element => {
                    if self.index_ >= self.len_ as usize {
                        self.stage_ = ArrayStage::Done;
                        continue;
                    }
                    if self.child_.is_none() {
                        self.child_ = Some(MpU64EncodeState::new_(self.values_[self.index_]));
                    }
                    let outcome = match self.child_.as_mut() {
                        Some(child) => child.feed_(&mut tx[written..]),
                        None => break,
                    };
                    match outcome {
                        Ok(EncodeMachineStatus::Progress { written: w, needed: _ }) => {
                            written += w;
                            break;
                        }
                        Ok(EncodeMachineStatus::Success { written: w, sum: _ }) => {
                            written += w;
                            self.index_ += 1;
                            self.child_ = None;
                        }
                        Err(err) => {
                            return Err(err.shift_(written, self.total_ + written));
                        }
                    }
                }
                ArrayStage::Done => {
                    self.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: self.total_,
                    });
                }
            }
        }
        self.total_ += written;
        Ok(EncodeMachineStatus::Progress {
            written,
            needed: 1,
        })
    }
}

impl<'v> TrEncodeMachine for &mut MpVecU64EncodeState<'v> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        (*self).feed_(tx)
    }
}

impl<'v> TrEncoder<[u64]> for MpVecU64Encoder<'v> {
    type Error = MpEncodeError;
    type Machine<'a> = &'a mut MpVecU64EncodeState<'v> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        &mut self.state_
    }
}
