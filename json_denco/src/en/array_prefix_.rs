//! JSON 数组编码的公共前缀推进。
//!
//! 这里只放 `[`、`,`、`]` 三个单字节 token 的状态推进；元素本身的编码由各
//! 类型的编码器负责。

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

/// 尽量写出数组前缀 token。
///
/// 返回 `true` 表示阶段已经推进到可以继续处理元素；返回 `false` 表示输出缓冲
/// 已满，调用方应先刷出缓冲。`close` 表示数组为空，需要在 `Open` 之后直接
/// 进入 `Close`。
pub(crate) fn advance_prefix_(
    stage: &mut ArrayStage,
    tx: &mut [u8],
    written: &mut usize,
    close: bool,
) -> bool {
    if *written == tx.len() {
        return false;
    }
    match stage {
        ArrayStage::Open => {
            tx[*written] = b'[';
            *written += 1;
            *stage = if close {
                ArrayStage::Close
            } else {
                ArrayStage::Element
            };
            true
        }
        ArrayStage::Comma => {
            tx[*written] = b',';
            *written += 1;
            *stage = ArrayStage::Element;
            true
        }
        ArrayStage::Close => {
            tx[*written] = b']';
            *written += 1;
            *stage = ArrayStage::Done;
            true
        }
        _ => true,
    }
}
