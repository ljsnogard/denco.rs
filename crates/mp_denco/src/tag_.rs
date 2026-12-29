//! MessagePack 格式常量。
//!
//! 所有 tag、掩码、长度边界和位宽都集中在这里，状态机代码不再直接写数值。

// -- 整数 --
/// positive fixint 的最大值，同时也是 fixint 的 tag 范围上界。
pub(crate) const FIXINT_MAX: u8 = 0x7f;
pub(crate) const TAG_UINT8: u8 = 0xcc;
pub(crate) const TAG_UINT16: u8 = 0xcd;
pub(crate) const TAG_UINT32: u8 = 0xce;
pub(crate) const TAG_UINT64: u8 = 0xcf;

// -- 有符号整数 --
/// negative fixint 的最小 tag（值域 `-32..=-1` 的最低位）。
pub(crate) const TAG_NEG_FIXINT_MIN: u8 = 0xe0;
/// negative fixint 的最小值（`0xe0` 对应的 `-32`）。
pub(crate) const NEG_FIXINT_MIN: i8 = -32;
pub(crate) const TAG_INT8: u8 = 0xd0;
pub(crate) const TAG_INT16: u8 = 0xd1;
pub(crate) const TAG_INT32: u8 = 0xd2;
pub(crate) const TAG_INT64: u8 = 0xd3;

// -- nil / bool / 浮点 --
pub(crate) const TAG_NIL: u8 = 0xc0;
pub(crate) const TAG_FALSE: u8 = 0xc2;
pub(crate) const TAG_TRUE: u8 = 0xc3;
pub(crate) const TAG_FLOAT32: u8 = 0xca;
pub(crate) const TAG_FLOAT64: u8 = 0xcb;

// -- str --
pub(crate) const TAG_FIXSTR_MIN: u8 = 0xa0;
pub(crate) const FIXSTR_LEN_MASK: u8 = 0x1f;
pub(crate) const TAG_FIXSTR_MAX: u8 = TAG_FIXSTR_MIN + FIXSTR_LEN_MASK;
pub(crate) const FIXSTR_MAX_LEN: u32 = FIXSTR_LEN_MASK as u32;
pub(crate) const TAG_STR8: u8 = 0xd9;
pub(crate) const TAG_STR16: u8 = 0xda;
pub(crate) const TAG_STR32: u8 = 0xdb;

// -- bin --
pub(crate) const TAG_BIN8: u8 = 0xc4;
pub(crate) const TAG_BIN16: u8 = 0xc5;
pub(crate) const TAG_BIN32: u8 = 0xc6;

// -- array --
pub(crate) const TAG_FIXARRAY_MIN: u8 = 0x90;
pub(crate) const FIXARRAY_LEN_MASK: u8 = 0x0f;
pub(crate) const TAG_FIXARRAY_MAX: u8 = TAG_FIXARRAY_MIN + FIXARRAY_LEN_MASK;
pub(crate) const FIXARRAY_MAX_LEN: u32 = FIXARRAY_LEN_MASK as u32;
pub(crate) const TAG_ARRAY16: u8 = 0xdc;
pub(crate) const TAG_ARRAY32: u8 = 0xdd;

// -- 宽度 --
/// tag 本身的字节数。
pub(crate) const TAG_LEN: u8 = 1;
/// fixint 没有 payload。
pub(crate) const WIDTH_0: u8 = 0;
pub(crate) const WIDTH_1: u8 = 1;
pub(crate) const WIDTH_2: u8 = 2;
pub(crate) const WIDTH_4: u8 = 4;
pub(crate) const WIDTH_8: u8 = 8;

// -- 位运算 --
pub(crate) const BITS_PER_BYTE: u32 = 8;
