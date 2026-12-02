use super::{error_::TrEncodeError, status_::EncodeMachineStatus};

/// 编码器的 sans-io 状态机。
///
/// 状态机不直接接触 IO：驱动把输出缓冲切片交给 [`feed`](TrEncodeMachine::feed)，
/// 状态机把已写出的字节数和进度通过 [`EncodeMachineStatus`] 返回；失败时返回
/// [`Err`]，错误类型必须携带输出偏移（见 [`TrEncodeError`]）。
pub trait TrEncodeMachine {
    /// 编码失败时报告的错误；必须提供已写出字节数。
    type Error: TrEncodeError;

    /// 推进编码，把输出写入 `tx`。
    ///
    /// 成功时 `tx[..written]` 有效；失败时 `tx[..error.written()]` 是有效前缀，
    /// 其余内容视为未定义，驱动可以选择保留有效前缀并丢弃其余部分。
    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error>;

    /// 在空输出缓冲上推进一次，用于查询当前状态。
    fn status(&mut self) -> Result<EncodeMachineStatus, Self::Error> {
        self.feed(&mut [0u8; 0usize])
    }
}
