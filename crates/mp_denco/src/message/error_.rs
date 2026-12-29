//! MP 复合层（消息层）解码错误。
//!
//! token/字节层错误（来自 `MpDecodeError`）与复合层语义错误
//! （`abs_denco::message::TrMessageError`）在这里统一包装，并携带「本次读取量 /
//! 累计读取量」，供外部驱动按 `TrDecodeError` 契约提交输入前缀。

use core::fmt;

use abs_denco::{
    de::TrDecodeError,
    message::{ErrorAttachment, TrMessageError},
};

use crate::MpDecodeKind;

/// MP 消息层解码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpMessageDecodeKind {
    /// 字节/token 层错误（MP 叶子 codec 或 token 语法错误）。
    Token(MpDecodeKind),
    /// 复合层语义错误（字段/variant/类型/计数）。
    Message(TrMessageError),
    /// 自由 map 的 key 形状不受协议支持。
    ///
    /// [`DecodeAction::NeedEntryOrEnd`](abs_denco::message::DecodeAction::NeedEntryOrEnd)
    /// 的 `key` 只接受叶子形状：[`ElemKind::Value`](abs_denco::message::ElemKind)
    /// 的 `String` / 整数 kind，或 `ElemKind::ValueOneOf` 的无 tag 联合（候选同样
    /// 只允许 `String` / 整数）。bool / char / float / unit / `Bytes` 候选与容器
    /// 形状都在 entry 位置报出。
    ///
    /// 动态 map 的 [`DecodeAction::NeedAnyEntryOrEnd`](abs_denco::message::DecodeAction::NeedAnyEntryOrEnd)
    /// 接受任意标量 key；复合 key（array / map）同样报本错误（动态值模型不保存
    /// 复合 key）。
    UnsupportedMapKey,
}

/// MP 消息层解码错误：携带失败定位。
///
/// `read` 是本次 `feed` 已消费的字节数（不含失败位置本身），`sum` 是自解码开始
/// 累计消费的字节数（含本次 `read`）；两者满足 `TrDecodeError` 契约。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MpMessageDecodeError {
    kind_: MpMessageDecodeKind,
    read_: usize,
    sum_: usize,
}

impl MpMessageDecodeError {
    /// 用给定组件构造一个消息层解码错误。
    ///
    /// 供格式驱动在 EOF / 窗口契约失败等场景合成定位错误；正常解析路径由产品机
    /// 内部构造。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::de::TrDecodeError;
    /// use mp_denco::{
    ///     MpDecodeKind,
    ///     message::{MpMessageDecodeError, MpMessageDecodeKind},
    /// };
    ///
    /// let error = MpMessageDecodeError::new(
    ///     MpMessageDecodeKind::Token(MpDecodeKind::UnexpectedEof),
    ///     0usize,
    ///     3usize,
    /// );
    /// assert_eq!(error.read(), 0usize);
    /// assert_eq!(error.sum(), 3usize);
    /// ```
    pub const fn new(kind: MpMessageDecodeKind, read: usize, sum: usize) -> Self {
        MpMessageDecodeError {
            kind_: kind,
            read_: read,
            sum_: sum,
        }
    }

    /// 错误种类。
    pub const fn kind(&self) -> MpMessageDecodeKind {
        self.kind_
    }

    /// 错误附件：错误来自 [`MpMessageDecodeKind::Message`] 时透传
    /// [`TrMessageError::attachment`]，其余种类返回 `None`。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{ErrorAttachment, ErrorPath, TrMessageError};
    /// use mp_denco::message::{MpMessageDecodeError, MpMessageDecodeKind};
    ///
    /// let mut path = ErrorPath::new();
    /// path.push_field("port");
    /// let error = TrMessageError::validation_failed("must not be zero").with_attachment(
    ///     ErrorAttachment::new().with_path(path).with_offset(5usize),
    /// );
    /// let wrapped = MpMessageDecodeError::new(
    ///     MpMessageDecodeKind::Message(error),
    ///     2usize,
    ///     7usize,
    /// );
    /// assert_eq!(wrapped.attachment().and_then(|a| a.offset()), Some(5usize));
    /// assert_eq!(wrapped.attachment().map(|a| a.path().to_string()), Some("$.port".into()));
    ///
    /// let token = MpMessageDecodeError::new(
    ///     MpMessageDecodeKind::UnsupportedMapKey,
    ///     0usize,
    ///     0usize,
    /// );
    /// assert_eq!(token.attachment(), None);
    /// ```
    pub const fn attachment(&self) -> Option<&'static ErrorAttachment> {
        match self.kind_ {
            MpMessageDecodeKind::Message(error) => error.attachment(),
            MpMessageDecodeKind::Token(_) | MpMessageDecodeKind::UnsupportedMapKey => None,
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

impl fmt::Display for MpMessageDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind_ {
            MpMessageDecodeKind::Token(kind) => write!(
                f,
                "MessagePack 消息层 token 错误（{kind:?}），本次读取 {}，累计 {} 字节",
                self.read_, self.sum_
            ),
            MpMessageDecodeKind::Message(error) => write!(
                f,
                "MessagePack 消息层语义错误（{error}），本次读取 {}，累计 {} 字节",
                self.read_, self.sum_
            ),
            MpMessageDecodeKind::UnsupportedMapKey => write!(
                f,
                "MessagePack 消息层不支持该 map key 类型，本次读取 {}，累计 {} 字节",
                self.read_, self.sum_
            ),
        }
    }
}

impl core::error::Error for MpMessageDecodeError {}

impl TrDecodeError for MpMessageDecodeError {
    fn read(&self) -> usize {
        self.read_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}
