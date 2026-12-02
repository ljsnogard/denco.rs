use super::status_::EncodeMachineStatus;

/// 编码器的 sans-io 状态机。
///
/// 状态机不直接接触 IO：驱动把输出缓冲切片交给 [`feed`](TrEncodeMachine::feed)，
/// 状态机把已写出的字节数和进度通过 [`EncodeMachineStatus`] 返回。
pub trait TrEncodeMachine {
    /// 推进编码，把输出写入 `tx`。
    fn feed(&mut self, tx: &mut [u8]) -> EncodeMachineStatus;

    /// 在空输出缓冲上推进一次，用于查询当前状态。
    fn status(&mut self) -> EncodeMachineStatus {
        self.feed(&mut [0u8; 0usize])
    }
}
