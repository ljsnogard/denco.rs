//! JSON 编解码错误类型。

use core::fmt;

use abs_denco::{
    de::TrDecodeError,
    en::TrEncodeError,
    message::{ErrorAttachment, TrMessageError},
};

/// JSON 编码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonEncodeKind {
    /// 字符串里出现了没有标准短转义的控制字符（`< 0x20` 且不是 `\n`/`\r`/
    /// `\t`/`\b`/`\f`）；这些标准短转义与 `"`、`\` 已由 format-layer 转义。
    InvalidString,
    /// 浮点值不是有限数（NaN / ±Inf）；JSON 没有对应字面量，无法编码。
    UnsupportedFloat,
    /// 自由 map 的 key 形状不受 JSON 对象模型支持。
    ///
    /// JSON 对象 key 只能是字符串；整数 key 以十进制文本写进字符串。bool /
    /// char / float / unit / `Bytes` 不能作为 key；`WriteEntryBeginOneOf` 的
    /// 无 tag 联合 key（自定义 key 类型）无法双向区分 `"42"` 与 `42`，也在此
    /// 报出。该错误在写出 key 前报出。
    UnsupportedMapKey,
    /// 复合层 generator 通过 [`abs_denco::message::EncodeAction::Fail`] 上报的
    /// 语义错误（适配器转换失败、校验失败、格式能力不支持等）。
    ///
    /// 错误附件（路径 / 校验消息 / 候选错误）保留在 `TrMessageError` 上，可通过
    /// [`JsonEncodeError::attachment`] 读取。
    Message(TrMessageError),
}

/// JSON 编码错误：携带失败前已写出的字节数。
///
/// 例如编码 `"ab\u{1}"` 时，开引号和 `ab` 已经写出，直到控制字符才失败；
/// 驱动通过 [`TrEncodeError::written`] / [`TrEncodeError::sum`] 知道有效前缀。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonEncodeError {
    kind_: JsonEncodeKind,
    written_: usize,
    sum_: usize,
}

impl JsonEncodeError {
    pub(crate) fn new_(kind: JsonEncodeKind, written: usize, sum: usize) -> Self {
        JsonEncodeError {
            kind_: kind,
            written_: written,
            sum_: sum,
        }
    }

    /// 错误种类。
    pub const fn kind(&self) -> JsonEncodeKind {
        self.kind_
    }

    /// 返回复合层语义错误携带的附件（若有）。
    ///
    /// 仅 [`JsonEncodeKind::Message`] 变体可能带附件；token 层错误（如
    /// `UnsupportedFloat`）返回 `None`。
    ///
    /// # Examples
    ///
    /// 通过一个只返回 `EncodeAction::Fail` 的最小 generator 驱动产品机：
    ///
    /// ```
    /// use abs_denco::en::TrEncodeMachine;
    /// use abs_denco::message::{EncodeAck, EncodeAction, TagWidth, TrMessageEncoder, TrMessageError};
    /// use json_denco::{
    ///     JsonEncodeKind,
    ///     message::{JsonEncodeState, JsonFormatConfig, JsonMessageEncoder},
    /// };
    ///
    /// struct FailingGenerator;
    ///
    /// impl<'v> TrMessageEncoder<'v> for FailingGenerator {
    ///     type Value = ();
    ///     const TAG_WIDTH: TagWidth = TagWidth::U16;
    ///
    ///     fn next(&mut self) -> EncodeAction<'v> {
    ///         EncodeAction::Fail(TrMessageError::validation_failed("bad"))
    ///     }
    ///
    ///     fn ack(&mut self, _ack: EncodeAck) {}
    /// }
    ///
    /// let config = JsonFormatConfig::compact_default();
    /// let mut state = JsonEncodeState::new();
    /// let mut generator = FailingGenerator;
    /// let mut encoder = JsonMessageEncoder::new(&mut generator, &mut state, &config);
    /// let mut out = [0u8; 8usize];
    /// let error = encoder.feed(&mut out).unwrap_err();
    /// assert_eq!(
    ///     error.kind(),
    ///     JsonEncodeKind::Message(TrMessageError::validation_failed("bad")),
    /// );
    /// assert_eq!(error.attachment(), None);
    /// ```
    pub const fn attachment(&self) -> Option<&'static ErrorAttachment> {
        match self.kind_ {
            JsonEncodeKind::Message(error) => error.attachment(),
            _ => None,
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

impl fmt::Display for JsonEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind_ {
            JsonEncodeKind::Message(error) => write!(
                f,
                "JSON 编码失败（{error}），本次写入 {}，累计 {} 字节",
                self.written_, self.sum_
            ),
            kind => write!(
                f,
                "JSON 编码失败（{kind:?}），本次写入 {}，累计 {} 字节",
                self.written_, self.sum_
            ),
        }
    }
}

impl core::error::Error for JsonEncodeError {}

impl TrEncodeError for JsonEncodeError {
    fn written(&self) -> usize {
        self.written_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}

/// JSON 解码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonDecodeKind {
    /// 语法不合法（字面量形态、数字语法、`true`/`false` 拼写等）。
    InvalidSyntax,
    /// 数字**文本本身**超出 128 位整数载体（如 39 位十进制整数）。
    ///
    /// 与 [`JsonDecodeKind::OutOfRange`] 区分：本变体表示文本已大到无法用
    /// `u128` 累积，`OutOfRange` 表示文本能解析但装不进目标类型。
    NumberOverflow,
    /// 值可以解析，但装不进目标类型（如 `u8` 收到 `-1`、`f32` 收到 `1e40`）。
    OutOfRange,
    /// `char` 目标收到的字符串不是恰好一个 Unicode 标量。
    InvalidChar,
    /// 输入提前结束。
    UnexpectedEof,
    /// 本实现不支持该转义。
    UnsupportedEscape,
    /// 借用型 decoder 的 span 路径要求完整 token 在一次 `feed` 中出现。
    NotContiguous,
}

/// JSON 解码错误：携带失败位置的 `read` / `sum`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonDecodeError {
    kind_: JsonDecodeKind,
    read_: usize,
    sum_: usize,
}

impl JsonDecodeError {
    pub(crate) fn new_(kind: JsonDecodeKind, read: usize, sum: usize) -> Self {
        JsonDecodeError {
            kind_: kind,
            read_: read,
            sum_: sum,
        }
    }

    /// 错误种类。
    pub const fn kind(&self) -> JsonDecodeKind {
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

impl fmt::Display for JsonDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "JSON 解码失败（{:?}），非法输入偏移 {}，累计 {} 字节",
            self.kind_, self.read_, self.sum_
        )
    }
}

impl core::error::Error for JsonDecodeError {}

impl TrDecodeError for JsonDecodeError {
    fn read(&self) -> usize {
        self.read_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}
