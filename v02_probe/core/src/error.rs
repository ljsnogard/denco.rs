//! 核心错误类型。

use core::fmt;

/// 格式实现自己的错误类型。
///
/// 核心层不假定格式错误的具体表示，只要求它能构造「自定义消息」错误，
/// 供类型层的 `Decode` / `Encode` 实现报告类型不匹配、字段缺失等问题。
pub trait FormatError: fmt::Debug + fmt::Display + core::error::Error + 'static {
    /// 用一段文本构造错误。
    fn custom(message: impl fmt::Display) -> Self;
}

/// 编解码核心错误。
///
/// `OutputFull` 与 `Incomplete` 是**驱动层控制流**：驱动可以扩容输出缓冲或
/// 继续读取输入后重试；`Format` 才是用户可见的格式/类型错误。
#[derive(Debug)]
pub enum Error<E> {
    /// 输出窗口空间不足；驱动层应扩容后重试。
    OutputFull,
    /// 输入窗口数据不足；驱动层应补数据后重试。
    Incomplete,
    /// 格式层报告的语义错误。
    Format(E),
}

impl<E> Error<E> {
    /// 构造一个格式错误。
    pub fn format(error: E) -> Self {
        Self::Format(error)
    }
}

impl<E: FormatError> Error<E> {
    /// 用一段文本构造格式错误。
    pub fn custom(message: impl fmt::Display) -> Self {
        Self::Format(E::custom(message))
    }
}

impl<E: fmt::Display> fmt::Display for Error<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutputFull => formatter.write_str("encode output buffer is full"),
            Self::Incomplete => formatter.write_str("decode input is incomplete"),
            Self::Format(error) => write!(formatter, "{}", error),
        }
    }
}

impl<E: core::error::Error + 'static> core::error::Error for Error<E> {}
