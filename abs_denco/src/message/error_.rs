//! 复合层语义错误。

use core::fmt;

/// 复合层（消息层）语义错误。
///
/// 不带偏移：偏移由 format 产品机按「本次 `feed` 已消费量 + 累计消费量」附加
/// （见 `abs_denco::de::TrDecodeError`）。token/格式层错误由 format crate 自己的
/// 错误类型携带 offset，产品机再把本错误包装进去。
///
/// # Examples
///
/// ```
/// use abs_denco::message::TrMessageError;
///
/// assert_eq!(
///     format!("{}", TrMessageError::MissingField),
///     "缺少必需字段"
/// );
/// assert_eq!(
///     format!("{}", TrMessageError::CountMismatch),
///     "容器声明的数量与实际元素数量不一致"
/// );
/// assert_eq!(
///     format!("{}", TrMessageError::OrderViolation),
///     "字段出现顺序违反 OrderPolicy::Fixed"
/// );
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrMessageError {
    /// 当前位置出现了 parser 未预期的 token。
    UnexpectedToken,
    /// token 的值类型与字段 schema 不符。
    WrongType,
    /// 遇到 schema 未声明的字段。
    UnknownField,
    /// 遇到 schema 未声明的 enum variant。
    UnknownVariant,
    /// 同一字段出现了多次，且策略为 `DuplicatePolicy::Error`。
    DuplicateField,
    /// 字段出现顺序违反 `OrderPolicy::Fixed`（要求声明顺序严格递增）。
    OrderViolation,
    /// 缺少必需字段。
    MissingField,
    /// 容器声明的数量与实际元素数量不一致。
    CountMismatch,
}

impl fmt::Display for TrMessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::UnexpectedToken => "当前位置出现未预期的 token",
            Self::WrongType => "值的类型与字段 schema 不符",
            Self::UnknownField => "遇到 schema 未声明的字段",
            Self::UnknownVariant => "遇到 schema 未声明的 enum variant",
            Self::DuplicateField => "同一字段出现了多次",
            Self::OrderViolation => "字段出现顺序违反 OrderPolicy::Fixed",
            Self::MissingField => "缺少必需字段",
            Self::CountMismatch => "容器声明的数量与实际元素数量不一致",
        };
        f.write_str(text)
    }
}

impl core::error::Error for TrMessageError {}

#[cfg(test)]
mod tests_ {
    use core::fmt::{self, Write as _};

    use super::TrMessageError;

    /// 固定大小的 `fmt::Write` 缓冲；让 Display 测试不依赖 `alloc`。
    struct TextBuf {
        bytes_: [u8; 64usize],
        len_: usize,
    }

    impl TextBuf {
        fn new_() -> Self {
            TextBuf {
                bytes_: [0u8; 64usize],
                len_: 0usize,
            }
        }

        fn as_str_(&self) -> &str {
            core::str::from_utf8(&self.bytes_[..self.len_]).expect("测试缓冲必须是合法 UTF-8")
        }
    }

    impl fmt::Write for TextBuf {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            let end = self.len_ + text.len();
            if end > self.bytes_.len() {
                return Err(fmt::Error);
            }
            self.bytes_[self.len_..end].copy_from_slice(text.as_bytes());
            self.len_ = end;
            Ok(())
        }
    }

    /// 把错误的 `Display` 渲染到栈上缓冲。
    fn render_(error: TrMessageError) -> TextBuf {
        let mut buf = TextBuf::new_();
        write!(&mut buf, "{}", error).expect("Display 写入不应失败");
        buf
    }

    /// 验证 `TrMessageError` 每个变体都有稳定的中文 `Display` 文案。
    /// Verify every `TrMessageError` variant has stable Chinese `Display` text.
    ///
    /// - 目标 / Goal：所有变体可读、可诊断，且文案固定。
    ///   / All variants are readable and their text is fixed.
    /// - 手段 / Method：把每个变体的 `Display` 输出写入栈上缓冲再比较文本。
    ///   / Render every variant's `Display` into a stack buffer and compare text.
    /// - 判定 / Criteria：文案逐字相等；`Error` trait 已实现（可作为
    ///   `&dyn core::error::Error` 使用）。
    ///   / The text matches exactly and the `Error` impl is usable as
    ///   `&dyn core::error::Error`.
    #[test]
    fn display_texts_() {
        assert_eq!(
            render_(TrMessageError::UnexpectedToken).as_str_(),
            "当前位置出现未预期的 token"
        );
        assert_eq!(
            render_(TrMessageError::WrongType).as_str_(),
            "值的类型与字段 schema 不符"
        );
        assert_eq!(
            render_(TrMessageError::UnknownField).as_str_(),
            "遇到 schema 未声明的字段"
        );
        assert_eq!(
            render_(TrMessageError::UnknownVariant).as_str_(),
            "遇到 schema 未声明的 enum variant"
        );
        assert_eq!(
            render_(TrMessageError::DuplicateField).as_str_(),
            "同一字段出现了多次"
        );
        assert_eq!(
            render_(TrMessageError::OrderViolation).as_str_(),
            "字段出现顺序违反 OrderPolicy::Fixed"
        );
        assert_eq!(
            render_(TrMessageError::MissingField).as_str_(),
            "缺少必需字段"
        );
        assert_eq!(
            render_(TrMessageError::CountMismatch).as_str_(),
            "容器声明的数量与实际元素数量不一致"
        );
        let dynamic: &dyn core::error::Error = &TrMessageError::MissingField;
        let mut buf = TextBuf::new_();
        write!(&mut buf, "{}", dynamic).expect("Display 写入不应失败");
        assert_eq!(buf.as_str_(), "缺少必需字段");
    }
}
