//! JSON 数组编码的结构阶段。
//!
//! `[`、`,`、`]` 的字节写法在 format-layer；这里只保留父状态机的阶段枚举。

/// JSON 数组编码阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArrayStage {
    /// 尚未写出 `[`。
    Open,
    /// 下一个字节是元素正文。
    Element,
    /// 下一个字节是 `,`。
    Comma,
    /// 下一个字节是 `]`。
    Close,
    /// 数组已经写完。
    Done,
}
