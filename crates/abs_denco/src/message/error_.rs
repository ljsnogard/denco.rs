//! 复合层语义错误、错误附件与路径。
//!
//! [`TrMessageError`] 是 `Copy` 的轻量错误载体：语义种类（[`TrMessageErrorKind`]）
//! 加上可选的 `&'static` 附件（[`ErrorAttachment`]，经 `with_attachment` 在错误
//! 路径一次性 `Box::leak` 固定，以保持 `Copy` 与格式错误类型兼容）。
//!
//! 附件承载路径、源位置、校验消息与回溯候选错误；`PartialEq` 只比较语义种类，
//! 便于错误种类断言不受附件影响。

use alloc::{boxed::Box, string::String, vec::Vec};
use core::fmt;

/// 错误路径片段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathSegment {
    /// 字段名（wire 上的 key 名）。
    Field(String),
    /// 序列 / 数组下标。
    Index(usize),
    /// 自由 map 的 key 文本。
    Key(String),
}

/// 从根到出错位置的结构化路径。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{ErrorPath, PathSegment};
///
/// let mut path = ErrorPath::new();
/// path.push_field("users");
/// path.push_index(1usize);
/// path.push_field("email");
/// assert_eq!(path.to_string(), "$.users[1].email");
/// assert_eq!(path.segments().len(), 3usize);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ErrorPath {
    segments_: Vec<PathSegment>,
}

impl ErrorPath {
    /// 空路径（根）。
    pub fn new() -> Self {
        ErrorPath {
            segments_: Vec::new(),
        }
    }

    /// 追加一个字段名片段。
    pub fn push_field(&mut self, name: impl Into<String>) {
        self.segments_.push(PathSegment::Field(name.into()));
    }

    /// 追加一个下标片段。
    pub fn push_index(&mut self, index: usize) {
        self.segments_.push(PathSegment::Index(index));
    }

    /// 追加一个 map key 片段。
    pub fn push_key(&mut self, key: impl Into<String>) {
        self.segments_.push(PathSegment::Key(key.into()));
    }

    /// 返回全部片段。
    pub fn segments(&self) -> &[PathSegment] {
        &self.segments_
    }

    /// 是否为空路径。
    pub fn is_empty(&self) -> bool {
        self.segments_.is_empty()
    }
}

impl fmt::Display for ErrorPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("$")?;
        for segment in &self.segments_ {
            match segment {
                PathSegment::Field(name) => write!(f, ".{name}")?,
                PathSegment::Index(index) => write!(f, "[{index}]")?,
                PathSegment::Key(key) => write!(f, "[{key:?}]")?,
            }
        }
        Ok(())
    }
}

/// 错误的可选附件：路径、源位置、校验消息与回溯候选错误。
///
/// # Examples
///
/// ```
/// use abs_denco::message::ErrorAttachment;
///
/// let attachment = ErrorAttachment::new()
///     .with_offset(12usize)
///     .with_violation("must not be zero");
/// assert_eq!(attachment.offset(), Some(12usize));
/// assert_eq!(attachment.violation(), Some("must not be zero"));
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ErrorAttachment {
    path_: ErrorPath,
    offset_: Option<usize>,
    violation_: Option<&'static str>,
    alternatives_: Vec<TrMessageError>,
}

impl ErrorAttachment {
    /// 空附件。
    pub fn new() -> Self {
        ErrorAttachment::default()
    }

    /// 设置结构化路径。
    pub fn with_path(mut self, path: ErrorPath) -> Self {
        self.path_ = path;
        self
    }

    /// 设置源位置（输入累计字节偏移）。
    pub fn with_offset(mut self, offset: usize) -> Self {
        self.offset_ = Some(offset);
        self
    }

    /// 设置校验消息。
    pub fn with_violation(mut self, violation: &'static str) -> Self {
        self.violation_ = Some(violation);
        self
    }

    /// 设置回溯适配器的候选错误（聚合诊断）。
    pub fn with_alternatives(mut self, alternatives: Vec<TrMessageError>) -> Self {
        self.alternatives_ = alternatives;
        self
    }

    /// 返回路径。
    pub fn path(&self) -> &ErrorPath {
        &self.path_
    }

    /// 返回源位置。
    pub fn offset(&self) -> Option<usize> {
        self.offset_
    }

    /// 返回校验消息。
    pub fn violation(&self) -> Option<&'static str> {
        self.violation_
    }

    /// 返回候选错误。
    pub fn alternatives(&self) -> &[TrMessageError] {
        &self.alternatives_
    }

    /// 是否没有任何信息。
    pub fn is_empty(&self) -> bool {
        self.path_.is_empty()
            && self.offset_.is_none()
            && self.violation_.is_none()
            && self.alternatives_.is_empty()
    }

    /// 只补缺失的路径与位置，保留已有信息（例如重放记录的原偏移）。
    pub fn merge_missing(&mut self, path: Option<ErrorPath>, offset: Option<usize>) {
        if self.path_.is_empty()
            && let Some(path) = path
            && !path.is_empty()
        {
            self.path_ = path;
        }
        if self.offset_.is_none() {
            self.offset_ = offset;
        }
    }
}

impl fmt::Display for ErrorAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.path_.is_empty() {
            write!(f, "，路径 {}", self.path_)?;
        }
        if let Some(offset) = self.offset_ {
            write!(f, "，位置 {offset}")?;
        }
        if let Some(violation) = self.violation_ {
            write!(f, "，校验 {violation}")?;
        }
        if !self.alternatives_.is_empty() {
            f.write_str("，候选错误 [")?;
            for (index, error) in self.alternatives_.iter().enumerate() {
                if index > 0usize {
                    f.write_str("; ")?;
                }
                write!(f, "{error}")?;
            }
            f.write_str("]")?;
        }
        Ok(())
    }
}

/// 复合层（消息层）语义错误的**语义种类**。
///
/// 一般使用 [`TrMessageError`] 的关联常量/构造器，不直接构造本枚举；需要分类
/// 处理错误时用 [`TrMessageError::kind`] 取回本类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrMessageErrorKind {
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
    /// 校验适配器（`Check`）拒绝；载荷为静态违规消息。
    ValidationFailed(&'static str),
    /// 限额 / 缓冲预算触发；载荷为限额名。
    LimitExceeded(&'static str),
    /// 当前格式或通道不支持该能力（动态值、回溯、扩展值等）。
    Unsupported(&'static str),
}

/// 复合层（消息层）语义错误。
///
/// 不携带格式偏移：偏移由 format 产品机按「本次 `feed` 已消费量 + 累计消费量」
/// 附加（见 `abs_denco::de::TrDecodeError`）。需要路径 / 源位置 / 校验消息 /
/// 回溯候选错误时，用 [`with_attachment`](Self::with_attachment) 附加
/// [`ErrorAttachment`]。
///
/// # Copy 与相等性
///
/// 本类型保持 `Copy`（附件是 `&'static` 引用，仅在错误路径一次性分配）。
/// `PartialEq` 只比较语义种类：`error == TrMessageError::MissingField` 不因附件
/// 不同而失败；需要区分附件时用 [`attachment`](Self::attachment)。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{TrMessageError, TrMessageErrorKind};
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
/// let attached = TrMessageError::validation_failed("must not be zero");
/// assert_eq!(
///     attached.kind(),
///     TrMessageErrorKind::ValidationFailed("must not be zero")
/// );
/// ```
#[derive(Clone, Copy, Debug)]
pub struct TrMessageError {
    kind_: TrMessageErrorKind,
    attachment_: Option<&'static ErrorAttachment>,
}

#[allow(non_upper_case_globals)]
impl TrMessageError {
    /// 当前位置出现了 parser 未预期的 token。
    pub const UnexpectedToken: Self = Self::from_kind(TrMessageErrorKind::UnexpectedToken);
    /// token 的值类型与字段 schema 不符。
    pub const WrongType: Self = Self::from_kind(TrMessageErrorKind::WrongType);
    /// 遇到 schema 未声明的字段。
    pub const UnknownField: Self = Self::from_kind(TrMessageErrorKind::UnknownField);
    /// 遇到 schema 未声明的 enum variant。
    pub const UnknownVariant: Self = Self::from_kind(TrMessageErrorKind::UnknownVariant);
    /// 同一字段出现了多次，且策略为 `DuplicatePolicy::Error`。
    pub const DuplicateField: Self = Self::from_kind(TrMessageErrorKind::DuplicateField);
    /// 字段出现顺序违反 `OrderPolicy::Fixed`。
    pub const OrderViolation: Self = Self::from_kind(TrMessageErrorKind::OrderViolation);
    /// 缺少必需字段。
    pub const MissingField: Self = Self::from_kind(TrMessageErrorKind::MissingField);
    /// 容器声明的数量与实际元素数量不一致。
    pub const CountMismatch: Self = Self::from_kind(TrMessageErrorKind::CountMismatch);

    /// 用语义种类构造（无附件）。
    pub const fn from_kind(kind: TrMessageErrorKind) -> Self {
        TrMessageError {
            kind_: kind,
            attachment_: None,
        }
    }

    /// 校验适配器拒绝；`message` 为静态违规消息。
    pub const fn validation_failed(message: &'static str) -> Self {
        Self::from_kind(TrMessageErrorKind::ValidationFailed(message))
    }

    /// 限额 / 缓冲预算触发；`limit` 为限额名。
    pub const fn limit_exceeded(limit: &'static str) -> Self {
        Self::from_kind(TrMessageErrorKind::LimitExceeded(limit))
    }

    /// 当前格式或通道不支持该能力；`what` 为能力名。
    pub const fn unsupported(what: &'static str) -> Self {
        Self::from_kind(TrMessageErrorKind::Unsupported(what))
    }

    /// 返回语义种类。
    pub const fn kind(self) -> TrMessageErrorKind {
        self.kind_
    }

    /// 返回错误附件（若有）。
    pub const fn attachment(self) -> Option<&'static ErrorAttachment> {
        self.attachment_
    }

    /// 附加错误信息；已有的附件会被替换。
    ///
    /// 附件在错误路径一次性 `Box::leak` 成 `&'static` 以保持本类型 `Copy`。
    pub fn with_attachment(self, attachment: ErrorAttachment) -> Self {
        if attachment.is_empty() {
            return self;
        }
        let static_attachment: &'static ErrorAttachment = Box::leak(Box::new(attachment));
        TrMessageError {
            kind_: self.kind_,
            attachment_: Some(static_attachment),
        }
    }

    /// 只在附件缺失路径/偏移时补上，保留已有附件（例如重放记录的原偏移）。
    pub fn attach_missing(self, path: Option<ErrorPath>, offset: Option<usize>) -> Self {
        if self.attachment_.is_none()
            && path.as_ref().is_none_or(ErrorPath::is_empty)
            && offset.is_none()
        {
            return self;
        }
        let mut attachment = match self.attachment_ {
            Some(existing) => existing.clone(),
            None => ErrorAttachment::new(),
        };
        attachment.merge_missing(path, offset);
        if Some(&attachment) == self.attachment_ {
            return self;
        }
        self.with_attachment(attachment)
    }
}

impl PartialEq for TrMessageError {
    fn eq(&self, other: &Self) -> bool {
        self.kind_ == other.kind_
    }
}

impl Eq for TrMessageError {}

impl fmt::Display for TrMessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self.kind_ {
            TrMessageErrorKind::UnexpectedToken => "当前位置出现未预期的 token",
            TrMessageErrorKind::WrongType => "值的类型与字段 schema 不符",
            TrMessageErrorKind::UnknownField => "遇到 schema 未声明的字段",
            TrMessageErrorKind::UnknownVariant => "遇到 schema 未声明的 enum variant",
            TrMessageErrorKind::DuplicateField => "同一字段出现了多次",
            TrMessageErrorKind::OrderViolation => "字段出现顺序违反 OrderPolicy::Fixed",
            TrMessageErrorKind::MissingField => "缺少必需字段",
            TrMessageErrorKind::CountMismatch => "容器声明的数量与实际元素数量不一致",
            TrMessageErrorKind::ValidationFailed(message) => {
                return match self.attachment_ {
                    Some(attachment) => write!(f, "校验失败：{message}{attachment}"),
                    None => write!(f, "校验失败：{message}"),
                };
            }
            TrMessageErrorKind::LimitExceeded(limit) => {
                return match self.attachment_ {
                    Some(attachment) => write!(f, "超过限额：{limit}{attachment}"),
                    None => write!(f, "超过限额：{limit}"),
                };
            }
            TrMessageErrorKind::Unsupported(what) => {
                return match self.attachment_ {
                    Some(attachment) => write!(f, "当前通道不支持：{what}{attachment}"),
                    None => write!(f, "当前通道不支持：{what}"),
                };
            }
        };
        match self.attachment_ {
            Some(attachment) => write!(f, "{text}{attachment}"),
            None => f.write_str(text),
        }
    }
}

impl core::error::Error for TrMessageError {}

#[cfg(test)]
mod tests_ {
    use alloc::{string::ToString as _, vec};

    use core::fmt::{self, Write as _};

    use super::{ErrorAttachment, ErrorPath, PathSegment, TrMessageError, TrMessageErrorKind};

    /// 固定大小的 `fmt::Write` 缓冲；让 Display 测试不依赖 `alloc` 之外的依赖。
    struct TextBuf {
        bytes_: [u8; 256usize],
        len_: usize,
    }

    impl TextBuf {
        fn new_() -> Self {
            TextBuf {
                bytes_: [0u8; 256usize],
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

    /// 验证 `TrMessageError` 每个语义种类都有稳定的中文 `Display` 文案。
    /// Verify every `TrMessageError` kind has stable Chinese `Display` text.
    ///
    /// - 目标 / Goal：所有旧种类可读、可诊断，且文案固定。
    ///   / All legacy kinds are readable and their text is fixed.
    /// - 手段 / Method：把每个种类的 `Display` 输出写入栈上缓冲再比较文本。
    ///   / Render every kind's `Display` into a stack buffer and compare text.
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

    /// 验证新错误种类与错误附件的 Display、相等性语义。
    /// Verify new error kinds and attachment display / equality semantics.
    ///
    /// - 目标 / Goal：`ValidationFailed`/`LimitExceeded`/`Unsupported` 文案固定；
    ///   附件只影响 Display，不影响 `PartialEq`；`kind()` 可取回带载荷种类。
    ///   / The new kinds render fixed text; attachments affect Display but not
    ///   `PartialEq`; `kind()` returns payload kinds.
    /// - 手段 / Method：构造带路径/偏移/候选错误的附件，附加后比较相等并渲染。
    ///   / Attach path/offset/alternatives, compare equality and render.
    /// - 判定 / Criteria：相等性只按语义种类；Display 包含路径与位置。
    ///   / Equality follows the semantic kind; Display contains path and offset.
    #[test]
    fn attachment_and_kinds_() {
        let mut path = ErrorPath::new();
        path.push_field("users");
        path.push_index(2usize);
        path.push_key("k");
        assert_eq!(path.to_string(), "$.users[2][\"k\"]");
        assert_eq!(path.segments().len(), 3usize);
        assert!(matches!(path.segments()[0usize], PathSegment::Field(_)));

        let attachment = ErrorAttachment::new()
            .with_path(path.clone())
            .with_offset(42usize)
            .with_violation("must not be zero")
            .with_alternatives(vec![TrMessageError::WrongType]);
        assert_eq!(attachment.path(), &path);
        assert_eq!(attachment.offset(), Some(42usize));
        assert_eq!(attachment.violation(), Some("must not be zero"));
        assert_eq!(attachment.alternatives(), &[TrMessageError::WrongType]);

        let base = TrMessageError::validation_failed("must not be zero");
        let attached = base.with_attachment(attachment.clone());
        assert_eq!(attached, base);
        assert_eq!(
            attached.kind(),
            TrMessageErrorKind::ValidationFailed("must not be zero")
        );
        assert_eq!(attached.attachment(), Some(&attachment));
        let rendered = render_(attached);
        assert!(rendered.as_str_().contains("路径 $.users[2][\"k\"]"));
        assert!(rendered.as_str_().contains("位置 42"));

        let limited = TrMessageError::limit_exceeded("max_depth");
        assert_eq!(render_(limited).as_str_(), "超过限额：max_depth");
        let unsupported = TrMessageError::unsupported("dynamic");
        assert_eq!(render_(unsupported).as_str_(), "当前通道不支持：dynamic");
    }

    /// 验证 `attach_missing` 只补缺失字段且保留已有重放偏移。
    /// Verify `attach_missing` fills only missing fields and keeps a replayed offset.
    ///
    /// - 目标 / Goal：已有 offset 的错误在附加路径时保留原偏移；无附件错误得到完整附件。
    ///   / An error with an offset keeps it when a path is attached; a bare error
    ///   gets a complete attachment.
    /// - 手段 / Method：对已带 offset 的错误补路径，对裸错误补路径和偏移，并比较结果。
    ///   / Attach a path to an offset-carrying error, and both to a bare error.
    /// - 判定 / Criteria：原偏移不变；裸错误两者都写入；空附件不改变错误。
    ///   / The original offset survives; the bare error receives both; empty
    ///   attachments leave the error unchanged.
    #[test]
    fn attach_missing_merges_() {
        let mut original = ErrorAttachment::new().with_offset(7usize);
        original.merge_missing(
            Some({
                let mut path = ErrorPath::new();
                path.push_field("a");
                path
            }),
            Some(99usize),
        );
        assert_eq!(original.offset(), Some(7usize));
        assert_eq!(original.path().to_string(), "$.a");

        let bare = TrMessageError::WrongType;
        let mut path = ErrorPath::new();
        path.push_field("x");
        let attached = bare.attach_missing(Some(path), Some(3usize));
        assert_eq!(attached, bare);
        assert_eq!(attached.attachment().and_then(|a| a.offset()), Some(3usize));
        assert_eq!(
            attached.attachment().map(|a| a.path().to_string()),
            Some("$.x".into())
        );

        assert_eq!(bare.attach_missing(None, None), bare);
        assert_eq!(bare.attachment(), None);
    }
}
