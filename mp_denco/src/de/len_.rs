//! MessagePack 解码的公共长度头工具。

use crate::{
    error_::{MpDecodeError, MpDecodeKind},
    tag_::{WIDTH_1, WIDTH_2, WIDTH_4},
};

/// 构造“非法 tag”错误；`read` 是失败字节在本段输入中的偏移，`sum` 是累计偏移。
pub(crate) fn invalid_tag_(read: usize, sum: usize) -> MpDecodeError {
    MpDecodeError::new_(MpDecodeKind::InvalidTag, read, sum)
}

/// 校验从 `index` 开始取 `count` 字节不会越过输入末尾。
pub(crate) fn take_(rx: &[u8], index: usize, count: usize) -> Result<usize, MpDecodeError> {
    let end = index
        .checked_add(count)
        .ok_or_else(|| MpDecodeError::new_(MpDecodeKind::LengthOverflow, index, index))?;
    if end > rx.len() {
        return Err(MpDecodeError::new_(
            MpDecodeKind::UnexpectedEof,
            rx.len(),
            rx.len(),
        ));
    }
    Ok(end)
}

/// 读取一个 `u8`，返回 `(新游标, 值)`。
pub(crate) fn read_u8_(rx: &[u8], index: usize) -> Result<(usize, u8), MpDecodeError> {
    let end = take_(rx, index, 1)?;
    Ok((end, rx[index]))
}

/// 读取一个大端 `u16`，返回 `(新游标, 值)`。
pub(crate) fn read_u16_(rx: &[u8], index: usize) -> Result<(usize, u16), MpDecodeError> {
    let end = take_(rx, index, 2)?;
    let mut bytes = [0u8; 2];
    bytes.copy_from_slice(&rx[index..end]);
    Ok((end, u16::from_be_bytes(bytes)))
}

/// 读取一个大端 `u32`，返回 `(新游标, 值)`。
pub(crate) fn read_u32_(rx: &[u8], index: usize) -> Result<(usize, u32), MpDecodeError> {
    let end = take_(rx, index, 4)?;
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&rx[index..end]);
    Ok((end, u32::from_be_bytes(bytes)))
}

/// 长度头 payload 的宽度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LenBytes {
    One,
    Two,
    Four,
}

impl LenBytes {
    /// payload 的字节数。
    pub(crate) fn count_(self) -> u8 {
        match self {
            Self::One => WIDTH_1,
            Self::Two => WIDTH_2,
            Self::Four => WIDTH_4,
        }
    }
}
