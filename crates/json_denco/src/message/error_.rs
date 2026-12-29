//! JSON 复合层（消息层）解码错误。
//!
//! token 层错误（来自 [`JsonDecodeError`]）与复合层语义错误
//! （`abs_denco::message::TrMessageError`）统一包装，并携带「本次读取量 /
//! 累计读取量」，供外部驱动按 `TrDecodeError` 契约提交输入前缀。

use core::fmt;

use abs_denco::{
    de::TrDecodeError,
    message::{ErrorAttachment, TrMessageError},
};

use crate::JsonDecodeKind;

/// JSON 消息层解码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonMessageDecodeKind {
    /// token 层错误（JSON 叶子 codec 或语法错误）。
    Token(JsonDecodeKind),
    /// 复合层语义错误（字段/variant/类型/计数）。
    Message(TrMessageError),
    /// 自由 map 的 key 形状不受协议支持。
    ///
    /// JSON 对象 key 恒为字符串：只接受
    /// [`ElemKind::Value`](abs_denco::message::ElemKind) 的 `String` / 整数 kind
    /// （整数 key 以十进制文本出现）。无 tag 联合（`ElemKind::ValueOneOf`，
    /// 自定义 key 类型）无法区分 `"42"` 是整数还是字符串，容器形状也不在对象
    /// key 模型内，二者都在 entry 位置报出。
    UnsupportedMapKey,
}

/// JSON 消息层解码错误：携带失败定位。
///
/// `read` 是本次 `feed` 已消费的字节数（不含失败位置本身），`sum` 是自解码开始
/// 累计消费的字节数（含本次 `read`）；两者满足 `TrDecodeError` 契约。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonMessageDecodeError {
    kind_: JsonMessageDecodeKind,
    read_: usize,
    sum_: usize,
}

impl JsonMessageDecodeError {
    /// 用给定组件构造一个消息层解码错误。
    ///
    /// 供格式驱动在 EOF / 窗口契约失败等场景合成定位错误；正常解析路径由产品机
    /// 内部构造。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::de::TrDecodeError;
    /// use json_denco::{
    ///     JsonDecodeKind,
    ///     message::{JsonMessageDecodeError, JsonMessageDecodeKind},
    /// };
    ///
    /// let error = JsonMessageDecodeError::new(
    ///     JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof),
    ///     0usize,
    ///     5usize,
    /// );
    /// assert_eq!(error.read(), 0usize);
    /// assert_eq!(error.sum(), 5usize);
    /// ```
    pub const fn new(kind: JsonMessageDecodeKind, read: usize, sum: usize) -> Self {
        JsonMessageDecodeError {
            kind_: kind,
            read_: read,
            sum_: sum,
        }
    }

    /// 错误种类。
    pub const fn kind(&self) -> JsonMessageDecodeKind {
        self.kind_
    }

    /// 返回复合层语义错误携带的附件（若有）。
    ///
    /// 仅 [`JsonMessageDecodeKind::Message`] 变体可能带附件（路径 / 源位置 /
    /// 校验消息 / 候选错误）；token 层错误（`Token`）与 `UnsupportedMapKey`
    /// 返回 `None`。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::TrMessageError;
    /// use json_denco::message::{JsonMessageDecodeError, JsonMessageDecodeKind};
    ///
    /// let error = JsonMessageDecodeError::new(
    ///     JsonMessageDecodeKind::Message(TrMessageError::MissingField),
    ///     0usize,
    ///     0usize,
    /// );
    /// let _ = error.attachment();
    /// ```
    pub const fn attachment(&self) -> Option<&'static ErrorAttachment> {
        match self.kind_ {
            JsonMessageDecodeKind::Message(error) => error.attachment(),
            _ => None,
        }
    }

    /// 父状态机接住子状态机错误时，把它重定位到父的输入坐标。
    ///
    /// `parent_read` 是父在本次 `feed` 中已消费、且发生在子错误之前的字节数；
    /// `parent_sum` 是父在本次 `feed` 之前累计消费的字节数。子错误的 `sum_`
    /// 不再累加，因为父的累计量已经包含子状态机在之前 `feed` 中消费的字节。
    pub(crate) fn rebase_(mut self, parent_read: usize, parent_sum: usize) -> Self {
        self.sum_ = parent_sum + self.read_;
        self.read_ += parent_read;
        self
    }
}

impl fmt::Display for JsonMessageDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind_ {
            JsonMessageDecodeKind::Token(kind) => write!(
                f,
                "JSON 消息层 token 错误（{kind:?}），本次读取 {}，累计 {} 字节",
                self.read_, self.sum_
            ),
            JsonMessageDecodeKind::Message(error) => write!(
                f,
                "JSON 消息层语义错误（{error}），本次读取 {}，累计 {} 字节",
                self.read_, self.sum_
            ),
            JsonMessageDecodeKind::UnsupportedMapKey => write!(
                f,
                "JSON 消息层不支持该 map key 类型，本次读取 {}，累计 {} 字节",
                self.read_, self.sum_
            ),
        }
    }
}

impl core::error::Error for JsonMessageDecodeError {}

impl TrDecodeError for JsonMessageDecodeError {
    fn read(&self) -> usize {
        self.read_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}
