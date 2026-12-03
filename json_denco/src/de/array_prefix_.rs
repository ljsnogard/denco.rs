//! JSON 数组解码的公共阶段。

/// JSON 数组解码阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArrayStage {
    /// 等待 `[`。
    Open,
    /// 等待第一个元素或 `]`。
    FirstOrEnd,
    /// 等待元素正文。
    Element,
    /// 等待 `,` 或 `]`。
    CommaOrEnd,
    /// 数组已经完成。
    Done,
}
