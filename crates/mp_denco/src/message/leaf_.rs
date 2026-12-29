//! MP 复合层叶子 codec：标量 / 字符串 / 字节串的跨 feed 解码器与编码器。
//!
//! 本模块是产品机的私有实现，不对外导出：解码器把 MP token 字节流推进到目标
//! Rust 类型（含目标类型范围检查与形态校验），编码器把 [`EncodeValue`] 写成
//! MessagePack 的**最小表示**（owned 字符串 / 字节串由编码器状态持有直到跨 feed
//! 写完）。
//!
//! 所有解码器都把「已读 tag / 已读长度前缀 / 已读 payload 数」保存在状态里，
//! 因此 1 字节窗口下可以安全跨 `feed`。错误偏移沿用 token 层契约：
//! `read` 是本次 `feed` 已消费的字节数（相对本次输入），`sum` 是自叶子开始累计
//! 消费的字节数；产品机接住后按 `MpDecodeError::rebase_` 重定位到绝对坐标。
//!
//! [`EncodeValue`]: abs_denco::message::EncodeValue

use alloc::{alloc::Global, string::String as AllocString, vec::Vec};

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{EncodeValue, TokenKind},
};
use abs_str::String;

use crate::{
    de::{BytesDecoder, StrDecoder, U64Decoder},
    en::{BytesEncoder, StrEncoder, U64Encoder},
    error_::{MpDecodeError, MpDecodeKind, MpEncodeError},
    format_::EncodeFormat,
    tag_::{
        BITS_PER_BYTE, FIXINT_MAX, NEG_FIXINT_MIN, TAG_BIN8, TAG_BIN16, TAG_BIN32, TAG_FALSE,
        TAG_FIXSTR_MIN, TAG_FLOAT32, TAG_FLOAT64, TAG_INT8, TAG_INT16, TAG_INT32, TAG_INT64,
        TAG_NEG_FIXINT_MIN, TAG_NIL, TAG_TRUE, TAG_UINT8, TAG_UINT16, TAG_UINT32, TAG_UINT64,
    },
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `u128`/`i128` 的 `bin` payload 长度（固定 16 字节大端）。
const BIN16_LEN: usize = 16usize;

/// 无符号窄整数（`u8`/`u16`/`u32`）的目标类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UIntTarget {
    U8,
    U16,
    U32,
}

impl UIntTarget {
    /// 值是否落在目标类型范围内。
    fn fits_(self, value: u64) -> bool {
        match self {
            UIntTarget::U8 => value <= u64::from(u8::MAX),
            UIntTarget::U16 => value <= u64::from(u16::MAX),
            UIntTarget::U32 => value <= u64::from(u32::MAX),
        }
    }
}

/// `u8`/`u16`/`u32` 的跨 feed 解码器。
///
/// 复用现有 [`U64Decoder`] 的 fixint/uint8/16/32/64 扫描（跨 feed），完成时再按
/// 目标类型做范围检查；越界报 [`MpDecodeKind::OutOfRange`]。
pub(super) struct NarrowUIntDecoder {
    target_: UIntTarget,
    inner_: U64Decoder,
}

impl NarrowUIntDecoder {
    fn new_(target: UIntTarget) -> Self {
        NarrowUIntDecoder {
            target_: target,
            inner_: U64Decoder::new(),
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        match self.inner_.machine().feed(rx)? {
            DecodeMachineStatus::Progress { read, needed } => {
                Ok(DecodeMachineStatus::Progress { read, needed })
            }
            DecodeMachineStatus::Success { read, sum } => {
                let Some(value) = self.inner_.value_() else {
                    return Err(MpDecodeError::new_(MpDecodeKind::InvalidTag, read, sum));
                };
                if self.target_.fits_(value) {
                    Ok(DecodeMachineStatus::Success { read, sum })
                } else {
                    Err(MpDecodeError::new_(MpDecodeKind::OutOfRange, read, sum))
                }
            }
        }
    }

    fn output_(&self) -> Result<LeafOutput, MpDecodeKind> {
        let Some(value) = self.inner_.value_() else {
            return Err(MpDecodeKind::InvalidTag);
        };
        let output = match self.target_ {
            UIntTarget::U8 => LeafOutput::U8(value as u8),
            UIntTarget::U16 => LeafOutput::U16(value as u16),
            UIntTarget::U32 => LeafOutput::U32(value as u32),
        };
        Ok(output)
    }
}

/// 有符号整数的目标类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntTarget {
    I8,
    I16,
    I32,
    I64,
}

impl IntTarget {
    /// 值是否落在目标类型范围内。
    fn fits_(self, value: i128) -> bool {
        match self {
            IntTarget::I8 => i8::try_from(value).is_ok(),
            IntTarget::I16 => i16::try_from(value).is_ok(),
            IntTarget::I32 => i32::try_from(value).is_ok(),
            IntTarget::I64 => i64::try_from(value).is_ok(),
        }
    }

    fn output_(self, value: i128) -> LeafOutput {
        match self {
            IntTarget::I8 => LeafOutput::I8(value as i8),
            IntTarget::I16 => LeafOutput::I16(value as i16),
            IntTarget::I32 => LeafOutput::I32(value as i32),
            IntTarget::I64 => LeafOutput::I64(value as i64),
        }
    }
}

/// 有符号扫描阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntStage {
    /// 等 tag 字节。
    Tag,
    /// 等 `width_` 字节大端 payload；`signed_` 区分 int / uint tag。
    Body {
        width_: u8,
        signed_: bool,
        pos_: u8,
    },
    Done,
}

/// `i8`/`i16`/`i32`/`i64` 的跨 feed 有符号解码器。
///
/// 接受 positive/negative fixint、`int8/16/32/64` 以及 `uint8/16/32/64` tag
/// （值在目标范围内即可），完成时按目标类型做范围检查。
pub(super) struct IntDecoder {
    target_: IntTarget,
    stage_: IntStage,
    raw_: u128,
    value_: Option<i128>,
    consumed_: usize,
}

impl IntDecoder {
    fn new_(target: IntTarget) -> Self {
        IntDecoder {
            target_: target,
            stage_: IntStage::Tag,
            raw_: 0u128,
            value_: None,
            consumed_: 0usize,
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                IntStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    let body = match tag {
                        tag if tag <= FIXINT_MAX => {
                            read += 1usize;
                            return self.complete_(i128::from(tag), read);
                        }
                        TAG_NEG_FIXINT_MIN..=u8::MAX => {
                            read += 1usize;
                            return self.complete_(i128::from(tag as i8), read);
                        }
                        TAG_INT8 => IntStage::Body {
                            width_: 1u8,
                            signed_: true,
                            pos_: 0u8,
                        },
                        TAG_INT16 => IntStage::Body {
                            width_: 2u8,
                            signed_: true,
                            pos_: 0u8,
                        },
                        TAG_INT32 => IntStage::Body {
                            width_: 4u8,
                            signed_: true,
                            pos_: 0u8,
                        },
                        TAG_INT64 => IntStage::Body {
                            width_: 8u8,
                            signed_: true,
                            pos_: 0u8,
                        },
                        TAG_UINT8 => IntStage::Body {
                            width_: 1u8,
                            signed_: false,
                            pos_: 0u8,
                        },
                        TAG_UINT16 => IntStage::Body {
                            width_: 2u8,
                            signed_: false,
                            pos_: 0u8,
                        },
                        TAG_UINT32 => IntStage::Body {
                            width_: 4u8,
                            signed_: false,
                            pos_: 0u8,
                        },
                        TAG_UINT64 => IntStage::Body {
                            width_: 8u8,
                            signed_: false,
                            pos_: 0u8,
                        },
                        _ => return Err(self.invalid_tag_(read)),
                    };
                    read += 1usize;
                    self.stage_ = body;
                }
                IntStage::Body {
                    width_,
                    signed_,
                    pos_,
                } => {
                    let width = usize::from(width_);
                    let mut pos = usize::from(pos_);
                    while pos < width {
                        let Some(&byte) = rx.get(read) else { break };
                        self.raw_ = (self.raw_ << BITS_PER_BYTE) | u128::from(byte);
                        pos += 1usize;
                        read += 1usize;
                    }
                    if pos < width {
                        self.stage_ = IntStage::Body {
                            width_,
                            signed_,
                            pos_: pos as u8,
                        };
                        self.consumed_ += read;
                        return Ok(DecodeMachineStatus::Progress {
                            read,
                            needed: width - pos,
                        });
                    }
                    let value = if signed_ {
                        sign_extend_(self.raw_, width)
                    } else {
                        self.raw_ as i128
                    };
                    return self.complete_(value, read);
                }
                IntStage::Done => {
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.consumed_,
                    });
                }
            }
        }
        self.consumed_ += read;
        Ok(DecodeMachineStatus::Progress {
            read,
            needed: 1usize,
        })
    }

    /// 完成一个数字：范围检查后置为完成态。
    fn complete_(
        &mut self,
        value: i128,
        read: usize,
    ) -> Result<DecodeMachineStatus, MpDecodeError> {
        let sum = self.consumed_ + read;
        if !self.target_.fits_(value) {
            return Err(MpDecodeError::new_(MpDecodeKind::OutOfRange, read, sum));
        }
        self.consumed_ = sum;
        self.value_ = Some(value);
        self.stage_ = IntStage::Done;
        Ok(DecodeMachineStatus::Success { read, sum })
    }

    /// 非法 tag：定位在 tag 字节本身。
    fn invalid_tag_(&self, read: usize) -> MpDecodeError {
        MpDecodeError::new_(MpDecodeKind::InvalidTag, read, self.consumed_ + read)
    }

    fn take_output_(&self) -> Result<LeafOutput, MpDecodeKind> {
        if self.stage_ != IntStage::Done {
            return Err(MpDecodeKind::InvalidTag);
        }
        let Some(value) = self.value_ else {
            return Err(MpDecodeKind::InvalidTag);
        };
        Ok(self.target_.output_(value))
    }
}

/// 把 `width` 字节的原始位模式符号扩展成 `i128`（`width` ∈ {1,2,4,8}）。
fn sign_extend_(raw: u128, width: usize) -> i128 {
    let bits = width * 8usize;
    if bits == 64usize {
        i128::from(raw as u64 as i64)
    } else {
        let shift = 64usize - bits;
        i128::from((((raw as u64) << shift) as i64) >> shift)
    }
}

/// `u128`/`i128` 的 bin16 目标类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bin16Target {
    U128,
    I128,
}

/// bin16 扫描阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bin16Stage {
    /// 等 `0xc4`/`0xc5`/`0xc6` tag。
    Tag,
    /// 等 `width_` 字节大端长度前缀。
    Len {
        width_: u8,
        pos_: u8,
    },
    /// 等 16 字节 payload。
    Body {
        pos_: u8,
    },
    Done,
}

/// `u128`/`i128` 的跨 feed 解码器：接受 bin8/16/32 中长度恰为 16 的形态。
///
/// 其它长度报 [`MpDecodeKind::InvalidTag`]，错误定位在长度头结束处。
pub(super) struct Bin16Decoder {
    target_: Bin16Target,
    stage_: Bin16Stage,
    len_: u32,
    buf_: [u8; BIN16_LEN],
    consumed_: usize,
}

impl Bin16Decoder {
    fn new_(target: Bin16Target) -> Self {
        Bin16Decoder {
            target_: target,
            stage_: Bin16Stage::Tag,
            len_: 0u32,
            buf_: [0u8; BIN16_LEN],
            consumed_: 0usize,
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                Bin16Stage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    let width = match tag {
                        TAG_BIN8 => 1u8,
                        TAG_BIN16 => 2u8,
                        TAG_BIN32 => 4u8,
                        _ => {
                            return Err(MpDecodeError::new_(
                                MpDecodeKind::InvalidTag,
                                read,
                                self.consumed_ + read,
                            ));
                        }
                    };
                    read += 1usize;
                    self.stage_ = Bin16Stage::Len {
                        width_: width,
                        pos_: 0u8,
                    };
                }
                Bin16Stage::Len { width_, pos_ } => {
                    let width = usize::from(width_);
                    let mut pos = usize::from(pos_);
                    while pos < width {
                        let Some(&byte) = rx.get(read) else { break };
                        self.len_ = (self.len_ << BITS_PER_BYTE) | u32::from(byte);
                        pos += 1usize;
                        read += 1usize;
                    }
                    if pos < width {
                        self.stage_ = Bin16Stage::Len {
                            width_,
                            pos_: pos as u8,
                        };
                        self.consumed_ += read;
                        return Ok(DecodeMachineStatus::Progress {
                            read,
                            needed: width - pos,
                        });
                    }
                    if self.len_ != BIN16_LEN as u32 {
                        return Err(MpDecodeError::new_(
                            MpDecodeKind::InvalidTag,
                            read,
                            self.consumed_ + read,
                        ));
                    }
                    self.stage_ = Bin16Stage::Body { pos_: 0u8 };
                }
                Bin16Stage::Body { pos_ } => {
                    let mut pos = usize::from(pos_);
                    while pos < BIN16_LEN {
                        let Some(&byte) = rx.get(read) else { break };
                        self.buf_[pos] = byte;
                        pos += 1usize;
                        read += 1usize;
                    }
                    if pos < BIN16_LEN {
                        self.stage_ = Bin16Stage::Body { pos_: pos as u8 };
                        self.consumed_ += read;
                        return Ok(DecodeMachineStatus::Progress {
                            read,
                            needed: BIN16_LEN - pos,
                        });
                    }
                    let sum = self.consumed_ + read;
                    self.consumed_ = sum;
                    self.stage_ = Bin16Stage::Done;
                    return Ok(DecodeMachineStatus::Success { read, sum });
                }
                Bin16Stage::Done => {
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.consumed_,
                    });
                }
            }
        }
        self.consumed_ += read;
        Ok(DecodeMachineStatus::Progress {
            read,
            needed: 1usize,
        })
    }

    fn take_output_(&self) -> Result<LeafOutput, MpDecodeKind> {
        if self.stage_ != Bin16Stage::Done {
            return Err(MpDecodeKind::InvalidTag);
        }
        let output = match self.target_ {
            Bin16Target::U128 => LeafOutput::U128(u128::from_be_bytes(self.buf_)),
            Bin16Target::I128 => LeafOutput::I128(i128::from_be_bytes(self.buf_)),
        };
        Ok(output)
    }
}

/// 浮点目标类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FloatTarget {
    F32,
    F64,
}

/// 浮点扫描阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FloatStage {
    /// 等 `0xca`/`0xcb` tag。
    Tag,
    /// 等 `width_` 字节大端 IEEE-754 payload。
    Body {
        width_: u8,
        pos_: u8,
    },
    Done,
}

/// `f32`/`f64` 的跨 feed 解码器。
///
/// `f32` 目标接受 `float32(0xca)` 与 `float64(0xcb)`：后者转 `f32`，有限值超出
/// `f32` 范围报 [`MpDecodeKind::OutOfRange`]，NaN/±Inf/次正规保留。`f64` 目标
/// 接受两者（`0xca` 精确扩展）。全 bit pattern 支持。
pub(super) struct FloatDecoder {
    target_: FloatTarget,
    stage_: FloatStage,
    width_: u8,
    bits_: u64,
    consumed_: usize,
}

impl FloatDecoder {
    fn new_(target: FloatTarget) -> Self {
        FloatDecoder {
            target_: target,
            stage_: FloatStage::Tag,
            width_: 0u8,
            bits_: 0u64,
            consumed_: 0usize,
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                FloatStage::Tag => {
                    let Some(&tag) = rx.get(read) else { break };
                    let width = match tag {
                        TAG_FLOAT32 => 4u8,
                        TAG_FLOAT64 => 8u8,
                        _ => {
                            return Err(MpDecodeError::new_(
                                MpDecodeKind::InvalidTag,
                                read,
                                self.consumed_ + read,
                            ));
                        }
                    };
                    read += 1usize;
                    self.width_ = width;
                    self.stage_ = FloatStage::Body {
                        width_: width,
                        pos_: 0u8,
                    };
                }
                FloatStage::Body { width_, pos_ } => {
                    let width = usize::from(width_);
                    let mut pos = usize::from(pos_);
                    while pos < width {
                        let Some(&byte) = rx.get(read) else { break };
                        self.bits_ = (self.bits_ << BITS_PER_BYTE) | u64::from(byte);
                        pos += 1usize;
                        read += 1usize;
                    }
                    if pos < width {
                        self.stage_ = FloatStage::Body {
                            width_,
                            pos_: pos as u8,
                        };
                        self.consumed_ += read;
                        return Ok(DecodeMachineStatus::Progress {
                            read,
                            needed: width - pos,
                        });
                    }
                    let sum = self.consumed_ + read;
                    if self.target_ == FloatTarget::F32 && self.width_ == 8u8 {
                        let value = f64::from_bits(self.bits_);
                        if value.is_finite() && value.abs() > f64::from(f32::MAX) {
                            return Err(MpDecodeError::new_(MpDecodeKind::OutOfRange, read, sum));
                        }
                    }
                    self.consumed_ = sum;
                    self.stage_ = FloatStage::Done;
                    return Ok(DecodeMachineStatus::Success { read, sum });
                }
                FloatStage::Done => {
                    self.consumed_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.consumed_,
                    });
                }
            }
        }
        self.consumed_ += read;
        Ok(DecodeMachineStatus::Progress {
            read,
            needed: 1usize,
        })
    }

    fn take_output_(&self) -> Result<LeafOutput, MpDecodeKind> {
        if self.stage_ != FloatStage::Done {
            return Err(MpDecodeKind::InvalidTag);
        }
        let output = match self.target_ {
            FloatTarget::F32 => {
                let value = if self.width_ == 4u8 {
                    f32::from_bits(self.bits_ as u32)
                } else {
                    f64::from_bits(self.bits_) as f32
                };
                LeafOutput::F32(value)
            }
            FloatTarget::F64 => {
                let value = if self.width_ == 4u8 {
                    f64::from(f32::from_bits(self.bits_ as u32))
                } else {
                    f64::from_bits(self.bits_)
                };
                LeafOutput::F64(value)
            }
        };
        Ok(output)
    }
}

/// bool 解码器：`0xc3` = true / `0xc2` = false，其它 tag 报 `InvalidTag`。
pub(super) struct BoolDecoder {
    value_: Option<bool>,
}

impl BoolDecoder {
    fn new_() -> Self {
        BoolDecoder { value_: None }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        let Some(&tag) = rx.first() else {
            return Ok(DecodeMachineStatus::Progress {
                read: 0usize,
                needed: 1usize,
            });
        };
        match tag {
            TAG_TRUE => {
                self.value_ = Some(true);
                Ok(DecodeMachineStatus::Success {
                    read: 1usize,
                    sum: 1usize,
                })
            }
            TAG_FALSE => {
                self.value_ = Some(false);
                Ok(DecodeMachineStatus::Success {
                    read: 1usize,
                    sum: 1usize,
                })
            }
            // 非法 tag 定位在 tag 字节本身（叶子起点，相对偏移 0）。
            _ => Err(MpDecodeError::new_(
                MpDecodeKind::InvalidTag,
                0usize,
                0usize,
            )),
        }
    }

    fn take_output_(&self) -> Result<LeafOutput, MpDecodeKind> {
        self.value_
            .map(LeafOutput::Bool)
            .ok_or(MpDecodeKind::InvalidTag)
    }
}

/// 叶子解码输出（owned；`String`/`Bytes` 先落 scratch 再借出 `ValueRef`）。
pub(super) enum LeafOutput {
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    I128(i128),
    F32(f32),
    F64(f64),
    Bool(bool),
    Char(char),
    Str(String<Global>),
    Bytes(Vec<u8>),
}

/// 跨 feed 的叶子解码器：按语义种类分派到具体标量/字符串 codec。
pub(super) enum LeafDecoder {
    /// `u8`/`u16`/`u32`：复用 `u64` 扫描 + 目标范围检查。
    NarrowUInt(NarrowUIntDecoder),
    /// `u64`：复用既有 [`U64Decoder`]。
    U64(U64Decoder),
    /// `i8`/`i16`/`i32`/`i64`：新增有符号扫描 + 目标范围检查。
    Int(IntDecoder),
    /// `u128`/`i128`：bin8/16/32 中长度 16 的 payload。
    Bin16(Bin16Decoder),
    /// `f32`/`f64`：`0xca`/`0xcb`。
    Float(FloatDecoder),
    /// `bool`：`0xc2`/`0xc3`。
    Bool(BoolDecoder),
    /// `char`：MP str 解码后校验恰好一个 Unicode 标量。
    Char(StrDecoder<Global>),
    /// UTF-8 字符串。
    Str(StrDecoder<Global>),
    /// 字节串。
    Bytes(BytesDecoder<Global>),
}

impl LeafDecoder {
    /// 按语义种类创建叶子解码器；`Unit` 返回 `None`。
    ///
    /// `Unit` 不走叶子 codec：产品机在 `NeedValue` / `NeedElemOrEnd` 的
    /// `Unit` 特判里直接读 nil（`0xc0`），保持既有路径。
    pub(super) fn new_for_(kind: TokenKind) -> Option<Self> {
        let decoder = match kind {
            TokenKind::U8 => LeafDecoder::NarrowUInt(NarrowUIntDecoder::new_(UIntTarget::U8)),
            TokenKind::U16 => LeafDecoder::NarrowUInt(NarrowUIntDecoder::new_(UIntTarget::U16)),
            TokenKind::U32 => LeafDecoder::NarrowUInt(NarrowUIntDecoder::new_(UIntTarget::U32)),
            TokenKind::U64 => LeafDecoder::U64(U64Decoder::new()),
            TokenKind::U128 => LeafDecoder::Bin16(Bin16Decoder::new_(Bin16Target::U128)),
            TokenKind::I8 => LeafDecoder::Int(IntDecoder::new_(IntTarget::I8)),
            TokenKind::I16 => LeafDecoder::Int(IntDecoder::new_(IntTarget::I16)),
            TokenKind::I32 => LeafDecoder::Int(IntDecoder::new_(IntTarget::I32)),
            TokenKind::I64 => LeafDecoder::Int(IntDecoder::new_(IntTarget::I64)),
            TokenKind::I128 => LeafDecoder::Bin16(Bin16Decoder::new_(Bin16Target::I128)),
            TokenKind::F32 => LeafDecoder::Float(FloatDecoder::new_(FloatTarget::F32)),
            TokenKind::F64 => LeafDecoder::Float(FloatDecoder::new_(FloatTarget::F64)),
            TokenKind::Bool => LeafDecoder::Bool(BoolDecoder::new_()),
            TokenKind::Char => LeafDecoder::Char(StrDecoder::new()),
            TokenKind::String => LeafDecoder::Str(StrDecoder::new()),
            TokenKind::Bytes => LeafDecoder::Bytes(BytesDecoder::new()),
            TokenKind::Unit => return None,
        };
        Some(decoder)
    }

    pub(super) fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, MpDecodeError> {
        match self {
            LeafDecoder::NarrowUInt(decoder) => decoder.feed_(rx),
            LeafDecoder::U64(decoder) => decoder.machine().feed(rx),
            LeafDecoder::Int(decoder) => decoder.feed_(rx),
            LeafDecoder::Bin16(decoder) => decoder.feed_(rx),
            LeafDecoder::Float(decoder) => decoder.feed_(rx),
            LeafDecoder::Bool(decoder) => decoder.feed_(rx),
            LeafDecoder::Char(decoder) => decoder.machine().feed(rx),
            LeafDecoder::Str(decoder) => decoder.machine().feed(rx),
            LeafDecoder::Bytes(decoder) => decoder.machine().feed(rx),
        }
    }

    /// 取出解码输出。
    ///
    /// 正常路径（`feed_` 刚返回 `Success`）不会失败；返回 `Err` 的两类情形：
    /// * `char` 的字符串不是恰好一个 Unicode 标量 → [`MpDecodeKind::InvalidChar`]；
    /// * 防御路径（状态未完成 / 内部不变量被破坏）→ [`MpDecodeKind::InvalidTag`]。
    pub(super) fn take_output_(self) -> Result<LeafOutput, MpDecodeKind> {
        match self {
            LeafDecoder::NarrowUInt(decoder) => decoder.output_(),
            LeafDecoder::U64(decoder) => decoder
                .try_into_output()
                .map(LeafOutput::U64)
                .map_err(|_| MpDecodeKind::InvalidTag),
            LeafDecoder::Int(decoder) => decoder.take_output_(),
            LeafDecoder::Bin16(decoder) => decoder.take_output_(),
            LeafDecoder::Float(decoder) => decoder.take_output_(),
            LeafDecoder::Bool(decoder) => decoder.take_output_(),
            LeafDecoder::Char(decoder) => {
                let text = decoder
                    .try_into_output()
                    .map_err(|_| MpDecodeKind::InvalidTag)?;
                let mut chars = text.chars();
                match (chars.next(), chars.next()) {
                    (Some(value), None) => Ok(LeafOutput::Char(value)),
                    _ => Err(MpDecodeKind::InvalidChar),
                }
            }
            LeafDecoder::Str(decoder) => decoder
                .try_into_output()
                .map(LeafOutput::Str)
                .map_err(|_| MpDecodeKind::InvalidTag),
            LeafDecoder::Bytes(decoder) => decoder
                .try_into_output()
                .map(LeafOutput::Bytes)
                .map_err(|_| MpDecodeKind::InvalidTag),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 定长 token 的最大字节数（`u128`/`i128` 的 `bin8(16)` = 1 + 1 + 16）。
const FIXED_MAX: usize = 18usize;

/// 定长字节 writer：一次构造完整 token 字节，按窗口分段写出。
pub(super) struct FixedEncoder {
    bytes_: [u8; FIXED_MAX],
    len_: usize,
    pos_: usize,
}

impl FixedEncoder {
    fn new_(bytes: &[u8]) -> Self {
        let mut buffer = [0u8; FIXED_MAX];
        let len = bytes.len();
        buffer[..len].copy_from_slice(bytes);
        FixedEncoder {
            bytes_: buffer,
            len_: len,
            pos_: 0usize,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        if self.pos_ == self.len_ {
            return Ok(EncodeMachineStatus::Success {
                written: 0usize,
                sum: self.pos_,
            });
        }
        if tx.is_empty() {
            return Ok(EncodeMachineStatus::Progress {
                written: 0usize,
                needed: self.len_ - self.pos_,
            });
        }
        let take = core::cmp::min(self.len_ - self.pos_, tx.len());
        tx[..take].copy_from_slice(&self.bytes_[self.pos_..self.pos_ + take]);
        self.pos_ += take;
        if self.pos_ == self.len_ {
            Ok(EncodeMachineStatus::Success {
                written: take,
                sum: self.pos_,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written: take,
                needed: self.len_ - self.pos_,
            })
        }
    }
}

/// owned 叶子数据（适配器合成的 wire 文本 / 字节串）。
enum OwnedData {
    /// owned UTF-8 字符串（`EncodeValue::OwnedString`）。
    Str(AllocString),
    /// owned 字节串（`EncodeValue::OwnedBytes`）。
    Bytes(Vec<u8>),
}

/// owned 字符串 / 字节串的跨 feed 编码器。
///
/// 适配器（如 `DisplayFromStr`）可以把临时字符串 / 字节串放进
/// [`EncodeValue::OwnedString`] / [`EncodeValue::OwnedBytes`]；本编码器把 owned
/// 数据保存在自身状态里，直到跨 feed 的长度头与 payload 全部写完，因此不需要
/// 自引用或 `unsafe`。
pub(super) struct OwnedLeafEncoder {
    data_: OwnedData,
    format_: EncodeFormat,
    body_pos_: usize,
    total_: usize,
}

impl OwnedLeafEncoder {
    fn new_(data: OwnedData) -> Self {
        let mut format = EncodeFormat::new_();
        match &data {
            OwnedData::Str(value) => {
                let _ = format.begin_str(value.len());
            }
            OwnedData::Bytes(value) => {
                let _ = format.begin_bin(value.len());
            }
        }
        OwnedLeafEncoder {
            data_: data,
            format_: format,
            body_pos_: 0usize,
            total_: 0usize,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        let OwnedLeafEncoder {
            data_,
            format_,
            body_pos_,
            total_,
        } = self;
        let (bytes, is_str) = match data_ {
            OwnedData::Str(value) => (value.as_bytes(), true),
            OwnedData::Bytes(value) => (value.as_slice(), false),
        };
        feed_owned_(bytes, format_, is_str, body_pos_, total_, tx)
    }
}

/// 按「长度头（可能跨 feed）+ 载荷分片」推进 owned 字符串 / 字节串的编码。
///
/// 与 `en::StrEncoder` / `en::BytesEncoder` 的 wire 行为一致：长度头由
/// [`EncodeFormat`] 写，超 32 位长度在写出任何字节前报
/// [`MpEncodeKind::LengthOverflow`](crate::MpEncodeKind::LengthOverflow)。
fn feed_owned_(
    bytes: &[u8],
    format: &mut EncodeFormat,
    is_str: bool,
    body_pos_: &mut usize,
    total_: &mut usize,
    tx: &mut [u8],
) -> Result<EncodeMachineStatus, MpEncodeError> {
    if let Some(kind) = if is_str {
        format.error_()
    } else {
        format.bin_error_()
    } {
        return Err(MpEncodeError::new_(kind, 0, 0));
    }
    let mut written = 0usize;
    loop {
        let header_done = if is_str {
            format.header_done_()
        } else {
            format.bin_header_done_()
        };
        if !header_done {
            written += if is_str {
                format.write_header(&mut tx[written..])
            } else {
                format.write_bin_header(&mut tx[written..])
            };
            let header_done = if is_str {
                format.header_done_()
            } else {
                format.bin_header_done_()
            };
            if !header_done {
                break;
            }
            continue;
        }
        let remaining = bytes.len() - *body_pos_;
        if remaining == 0usize {
            *total_ += written;
            return Ok(EncodeMachineStatus::Success {
                written,
                sum: *total_,
            });
        }
        if written == tx.len() {
            break;
        }
        let take = core::cmp::min(remaining, tx.len() - written);
        tx[written..written + take].copy_from_slice(&bytes[*body_pos_..*body_pos_ + take]);
        written += take;
        *body_pos_ += take;
    }
    *total_ += written;
    let needed = if is_str {
        if format.header_done_() {
            bytes.len() - *body_pos_
        } else {
            format.header_needed_()
        }
    } else if format.bin_header_done_() {
        bytes.len() - *body_pos_
    } else {
        format.bin_header_needed_()
    };
    Ok(EncodeMachineStatus::Progress { written, needed })
}

/// 叶子编码器：按 [`EncodeValue`] 变体选择 MP 最小表示。
///
/// 借用字符串 / 字节串直接引用源值；owned 数据交给 [`OwnedLeafEncoder`] 跨 feed
/// 持有，因此 `EncodeAction` 生命周期结束后仍可安全写完。
pub(super) enum LeafEncoder<'v> {
    /// 无符号整数（`u8`/`u16`/`u32`/`u64`）：值提升为 `u64` 走既有最小表示。
    UInt(U64Encoder),
    /// 定长字节 token（有符号整数 / 128 位 bin16 / 浮点 / bool / char / nil）。
    Fixed(FixedEncoder),
    /// UTF-8 字符串。
    Str(StrEncoder<'v>),
    /// 字节串。
    Bytes(BytesEncoder<'v>),
    /// owned 字符串 / 字节串（适配器合成，状态自持有数据）。
    Owned(OwnedLeafEncoder),
}

impl<'v> LeafEncoder<'v> {
    pub(super) fn new_(value: EncodeValue<'v>) -> Self {
        match value {
            EncodeValue::U8(value) => LeafEncoder::UInt(U64Encoder::new(u64::from(value))),
            EncodeValue::U16(value) => LeafEncoder::UInt(U64Encoder::new(u64::from(value))),
            EncodeValue::U32(value) => LeafEncoder::UInt(U64Encoder::new(u64::from(value))),
            EncodeValue::U64(value) => LeafEncoder::UInt(U64Encoder::new(value)),
            EncodeValue::U128(value) => {
                let (bytes, len) = u128_bytes_(value);
                LeafEncoder::Fixed(FixedEncoder::new_(&bytes[..len]))
            }
            EncodeValue::I8(value) => {
                let (bytes, len) = signed_bytes_(i64::from(value));
                LeafEncoder::Fixed(FixedEncoder::new_(&bytes[..len]))
            }
            EncodeValue::I16(value) => {
                let (bytes, len) = signed_bytes_(i64::from(value));
                LeafEncoder::Fixed(FixedEncoder::new_(&bytes[..len]))
            }
            EncodeValue::I32(value) => {
                let (bytes, len) = signed_bytes_(i64::from(value));
                LeafEncoder::Fixed(FixedEncoder::new_(&bytes[..len]))
            }
            EncodeValue::I64(value) => {
                let (bytes, len) = signed_bytes_(value);
                LeafEncoder::Fixed(FixedEncoder::new_(&bytes[..len]))
            }
            EncodeValue::I128(value) => {
                let (bytes, len) = i128_bytes_(value);
                LeafEncoder::Fixed(FixedEncoder::new_(&bytes[..len]))
            }
            EncodeValue::F32(value) => {
                let (bytes, len) = f32_bytes_(value);
                LeafEncoder::Fixed(FixedEncoder::new_(&bytes[..len]))
            }
            EncodeValue::F64(value) => {
                let (bytes, len) = f64_bytes_(value);
                LeafEncoder::Fixed(FixedEncoder::new_(&bytes[..len]))
            }
            EncodeValue::Bool(value) => {
                let tag = if value { TAG_TRUE } else { TAG_FALSE };
                LeafEncoder::Fixed(FixedEncoder::new_(&[tag]))
            }
            EncodeValue::Char(value) => {
                let (bytes, len) = char_bytes_(value);
                LeafEncoder::Fixed(FixedEncoder::new_(&bytes[..len]))
            }
            EncodeValue::String(value) => LeafEncoder::Str(StrEncoder::new(value)),
            EncodeValue::OwnedString(value) => {
                LeafEncoder::Owned(OwnedLeafEncoder::new_(OwnedData::Str(value)))
            }
            EncodeValue::Bytes(value) => LeafEncoder::Bytes(BytesEncoder::new(value)),
            EncodeValue::OwnedBytes(value) => {
                LeafEncoder::Owned(OwnedLeafEncoder::new_(OwnedData::Bytes(value)))
            }
            EncodeValue::Null => LeafEncoder::Fixed(FixedEncoder::new_(&[TAG_NIL])),
        }
    }

    pub(super) fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, MpEncodeError> {
        match self {
            LeafEncoder::UInt(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Fixed(encoder) => encoder.feed_(tx),
            LeafEncoder::Str(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Bytes(encoder) => encoder.machine().feed(tx),
            LeafEncoder::Owned(encoder) => encoder.feed_(tx),
        }
    }
}

/// `u128` 的 MP 编码：`bin8(16)` 大端。
fn u128_bytes_(value: u128) -> ([u8; FIXED_MAX], usize) {
    let mut bytes = [0u8; FIXED_MAX];
    bytes[0] = TAG_BIN8;
    bytes[1] = BIN16_LEN as u8;
    bytes[2..].copy_from_slice(&value.to_be_bytes());
    (bytes, FIXED_MAX)
}

/// `i128` 的 MP 编码：`bin8(16)` 二进制补码大端。
fn i128_bytes_(value: i128) -> ([u8; FIXED_MAX], usize) {
    let mut bytes = [0u8; FIXED_MAX];
    bytes[0] = TAG_BIN8;
    bytes[1] = BIN16_LEN as u8;
    bytes[2..].copy_from_slice(&value.to_be_bytes());
    (bytes, FIXED_MAX)
}

/// `i8..=i64` 的最小 signed 表示：positive/negative fixint、int8/16/32/64。
fn signed_bytes_(value: i64) -> ([u8; 9usize], usize) {
    let mut bytes = [0u8; 9usize];
    if (i64::from(NEG_FIXINT_MIN)..=i64::from(FIXINT_MAX)).contains(&value) {
        bytes[0] = value as i8 as u8;
        return (bytes, 1usize);
    }
    if let Ok(small) = i8::try_from(value) {
        bytes[0] = TAG_INT8;
        bytes[1] = small as u8;
        return (bytes, 2usize);
    }
    if let Ok(small) = i16::try_from(value) {
        bytes[0] = TAG_INT16;
        bytes[1..3usize].copy_from_slice(&small.to_be_bytes());
        return (bytes, 3usize);
    }
    if let Ok(small) = i32::try_from(value) {
        bytes[0] = TAG_INT32;
        bytes[1..5usize].copy_from_slice(&small.to_be_bytes());
        return (bytes, 5usize);
    }
    bytes[0] = TAG_INT64;
    bytes[1..9usize].copy_from_slice(&value.to_be_bytes());
    (bytes, 9usize)
}

/// `f32` 的 MP 编码：`float32(0xca)` + 4 字节大端 IEEE-754。
fn f32_bytes_(value: f32) -> ([u8; 5usize], usize) {
    let mut bytes = [0u8; 5usize];
    bytes[0] = TAG_FLOAT32;
    bytes[1..].copy_from_slice(&value.to_bits().to_be_bytes());
    (bytes, 5usize)
}

/// `f64` 的 MP 编码：`float64(0xcb)` + 8 字节大端 IEEE-754。
fn f64_bytes_(value: f64) -> ([u8; 9usize], usize) {
    let mut bytes = [0u8; 9usize];
    bytes[0] = TAG_FLOAT64;
    bytes[1..].copy_from_slice(&value.to_bits().to_be_bytes());
    (bytes, 9usize)
}

/// `char` 的 MP 编码：fixstr(1..4 字节 UTF-8)，天然无需转义。
fn char_bytes_(value: char) -> ([u8; 5usize], usize) {
    let mut bytes = [0u8; 5usize];
    let len = value.len_utf8();
    bytes[0] = TAG_FIXSTR_MIN | len as u8;
    value.encode_utf8(&mut bytes[1..]);
    (bytes, 1usize + len)
}
