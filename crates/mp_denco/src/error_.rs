//! MessagePack 编解码错误类型。

use core::fmt;

use abs_denco::{
    de::TrDecodeError,
    en::TrEncodeError,
    message::{ErrorAttachment, TrMessageError},
};

/// MessagePack 编码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpEncodeKind {
    /// 长度超出 MessagePack 的 32 位长度字段。
    LengthOverflow,
    /// 自由 map 的 key 形状不受协议支持。
    ///
    /// `WriteEntryBegin` / `WriteEntryBeginOneOf` 的 kind 必须是 `String` 或整数；
    /// 联合 key 的 concrete kind 还必须属于声明的 `keys`。该错误在 key 写出前
    /// 报出（尚未写出任何字节）。
    UnsupportedMapKey,
    /// enum 表示含 `Auto` 轴，不能用于编码。
    ///
    /// `Auto`（[`MpEnumWrap::Auto`](crate::message::MpEnumWrap::Auto) /
    /// [`MpEnumIdentity::Auto`](crate::message::MpEnumIdentity::Auto)）只允许解码：
    /// 编码侧没有足够信息选择具体 wire，必须显式给出具体维度。该错误在 enum 头
    /// 写出前报出（尚未写出任何字节），避免静默退化成默认表示。
    UnsupportedEnumAuto,
    /// 复合层编码错误：generator 通过
    /// [`EncodeAction::Fail`](abs_denco::message::EncodeAction::Fail) 上报的适配器
    /// 转换失败、校验失败或格式能力不支持等错误。
    ///
    /// 错误附件（路径、校验消息、候选错误等）保留在 [`TrMessageError`] 中，可经
    /// [`MpEncodeError::attachment`] 取得；`Display` 文案为现有前缀加上语义错误。
    Message(TrMessageError),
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

    /// 错误附件：错误来自 [`MpEncodeKind::Message`] 时透传
    /// [`TrMessageError::attachment`]，其余种类返回 `None`。
    ///
    /// 该访问器用于读取 generator 经
    /// [`EncodeAction::Fail`](abs_denco::message::EncodeAction::Fail) 上报的路径 /
    /// 校验 / 候选错误附件。
    pub const fn attachment(&self) -> Option<&'static ErrorAttachment> {
        match self.kind_ {
            MpEncodeKind::Message(error) => error.attachment(),
            MpEncodeKind::LengthOverflow
            | MpEncodeKind::UnsupportedMapKey
            | MpEncodeKind::UnsupportedEnumAuto => None,
        }
    }

    /// 父状态机接住子状态机错误时，把它重定位到父的输出坐标。
    ///
    /// 子错误的 `written_` 是本次 `feed` 写入子 `tx` 的字节数；父已经处理过的
    /// 前缀由 `parent_written` / `parent_sum` 给出。子错误的 `sum_` 不再累加，
    /// 因为父的累计量已经包含子状态机在之前 `feed` 中写出的字节。
    pub(crate) fn rebase_(mut self, parent_written: usize, parent_sum: usize) -> Self {
        self.sum_ = parent_sum + self.written_;
        self.written_ += parent_written;
        self
    }
}

impl fmt::Display for MpEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind_ {
            MpEncodeKind::Message(error) => write!(
                f,
                "MessagePack 编码失败（{error}），本次写入 {}，累计 {} 字节",
                self.written_, self.sum_
            ),
            kind => write!(
                f,
                "MessagePack 编码失败（{kind:?}），本次写入 {}，累计 {} 字节",
                self.written_, self.sum_
            ),
        }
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
    /// 数值 token 形态合法，但值落在目标 Rust 类型范围之外。
    ///
    /// 例如 `u8` 目标收到 `uint16` 的 300、`i8` 目标收到 `uint8` 的 200、
    /// `f32` 目标收到超出 `f32` 范围的有限 `f64`。错误的 `read` / `sum` 指向
    /// 已完成解析的数字末尾（便于驱动定位）。
    OutOfRange,
    /// `char` 目标的字符串不是恰好一个 Unicode 标量。
    ///
    /// 空字符串或多标量字符串都报此错误；非法 UTF-8 仍报
    /// [`MpDecodeKind::InvalidUtf8`]。错误的 `read` / `sum` 指向字符串 token
    /// 结束处（校验发生在解码完成之后）。
    InvalidChar,
    /// 借用型 decoder 的 span 路径要求完整 token 在一次 `feed` 中出现。
    NotContiguous,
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

    /// 父状态机接住子状态机错误时，把它重定位到父的输入坐标。
    ///
    /// 子错误的 `read_` 是本次 `feed` 从子 `rx` 消费的字节数；父已经处理过的
    /// 前缀由 `parent_read` / `parent_sum` 给出。子错误的 `sum_` 不再累加，
    /// 因为父的累计量已经包含子状态机在之前 `feed` 中消费的字节。
    pub(crate) fn rebase_(mut self, parent_read: usize, parent_sum: usize) -> Self {
        self.sum_ = parent_sum + self.read_;
        self.read_ += parent_read;
        self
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
