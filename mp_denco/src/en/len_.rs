//! MessagePack 编码的公共长度工具。

use crate::error_::MpEncodeKind;

/// 把 `usize` 长度收窄成 MessagePack 的 32 位长度字段。
pub(crate) fn checked_len_(len: usize) -> Result<u32, MpEncodeKind> {
    u32::try_from(len).map_err(|_| MpEncodeKind::LengthOverflow)
}

/// 取大端表示中第 `pos` 个字节（`pos == 0` 是最低字节）。
pub(crate) fn be_byte_(value: u32, pos: u8) -> u8 {
    (value >> (8 * pos as u32)) as u8
}
