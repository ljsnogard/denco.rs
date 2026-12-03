use super::{error_::TrDecodeError, status_::DecodeMachineStatus};

/// 流式解码状态机。
///
/// `feed` 接收的输入切片是短命的（例如 ring buffer 借出的段），状态机**不得**
/// 保存它。需要输出借用输入缓存的场景请用
/// [`TrBorrowingDecodeMachine`]。
///
/// 失败时返回 [`Err`]，错误类型必须携带失败偏移（见 [`TrDecodeError`]）。
pub trait TrDecodeMachine {
    /// 解码失败时报告的错误；必须提供本次读取量与累计读取量。
    type Error: TrDecodeError;

    /// 推进解码，消费 `rx` 的前缀。
    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error>;

    /// 在空输入上推进一次，用于查询当前状态。
    fn status(&mut self) -> Result<DecodeMachineStatus, Self::Error> {
        self.feed(&[0u8; 0usize])
    }
}

/// 零拷贝解码状态机。
///
/// `feed` 接收的切片活到 `'buf`，状态机可以保存它，供 `Output` 直接借用。
/// 这要求调用方提供稳定的输入缓存（mmap、驱动方缓冲、整条消息），并且在输出
/// 使用结束前不覆盖/释放该缓存。
///
/// 一个 token 必须完整落在一次 `feed` 的切片里；跨窗口时零拷贝输出无法拼成
/// 连续 `&'buf T`，应返回格式层的 `NotContiguous` 错误，由调用方改用 sink
/// 路径。
pub trait TrBorrowingDecodeMachine<'buf> {
    /// 解码失败时报告的错误；必须提供本次读取量与累计读取量。
    type Error: TrDecodeError;

    /// 推进解码，消费 `rx` 的前缀；`rx` 的切片可以保存到 `'buf`。
    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error>;

    /// 在空输入上推进一次，用于查询当前状态。
    fn status(&mut self) -> Result<DecodeMachineStatus, Self::Error> {
        self.feed(&[0u8; 0usize])
    }
}
