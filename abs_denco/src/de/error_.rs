//! 解码错误的通用契约。

/// 解码状态机失败时必须提供的输入定位信息。
///
/// 失败点必须由状态机报告，不能交给驱动推断。例如：
///
/// * JSON 数字在累积若干位后溢出：机器已经消费了前面的合法数字；
/// * JSON 字符串在读到某个字节时发现非法转义：前面的字节已经消费；
/// * 输入提前结束：机器已经消费了当前可用的前缀。
///
/// 驱动据此提交 `rx[..read()]`、报告 `sum()`（累计消费量），在异步段、短读等
/// 场景下也不会把未消费的尾巴算进去。
///
/// `sum` 包含本次的 `read`。
pub trait TrDecodeError: core::error::Error {
    /// 失败判定前，本次 `feed` 已从 `rx` 消费的字节数。
    ///
    /// 失败所在的字节不计入，因此它同时是 `rx` 中非法输入的偏移量。
    fn read(&self) -> usize;

    /// 自解码开始到失败判定为止累计消费的字节数，包含本次的 `read`。
    fn sum(&self) -> usize;
}

impl TrDecodeError for core::convert::Infallible {
    fn read(&self) -> usize {
        0
    }

    fn sum(&self) -> usize {
        0
    }
}
