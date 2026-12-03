//! 编码错误的通用契约。

/// 编码状态机失败时必须提供的输出定位信息。
///
/// 编码也可能在“写了一半”之后才发现错误，例如：
///
/// * JSON 字符串里出现未转义的控制字符：机器已经写出了开引号和前面的字节，
///   直到遇到非法字符才失败；
/// * JSON 不允许 `NaN` / `Infinity`：机器在写出任何字节前就能失败。
///
/// 驱动需要 [`written`](Self::written) / [`sum`](Self::sum) 知道哪些输出是有效的、
/// 总共写到了哪里，才能截断、重试或报告精确的错误位置。
///
/// `sum` 包含本次的 `written`。
pub trait TrEncodeError: core::error::Error {
    /// 失败判定前，本次 `feed` 已写入 `tx` 的字节数；`tx[..written()]` 是有效前缀。
    fn written(&self) -> usize;

    /// 自编码开始到失败判定为止累计写入的字节数，包含本次的 `written`。
    fn sum(&self) -> usize;
}

impl TrEncodeError for core::convert::Infallible {
    fn written(&self) -> usize {
        0
    }

    fn sum(&self) -> usize {
        0
    }
}
