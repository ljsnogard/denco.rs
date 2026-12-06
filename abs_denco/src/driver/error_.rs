//! 驱动层公共错误类型。
//!
//! 计划路径：`abs_denco::driver::DriverError`。本文件不依赖任何具体后端，
//! `no_std` 可用（只用 `core`）。

use core::fmt;

/// 驱动层错误。
///
/// 泛型参数 `TyMachineErr` 是编码/解码状态机（格式层）的错误，`TyIoErr` 是
/// 设备/适配器的错误。驱动只负责**区分与转发**：
///
/// * 状态机错误原样携带（`Machine`）：它已实现 `TrDecodeError` /
///   `TrEncodeError`，带 `read()` / `written()` / `sum()` 偏移；
/// * 设备错误原样携带（`Io`）：类型由设备决定（如 `std::io::Error`、
///   `abs_buff` 设备的 tag 错误）；
/// * 取消、EOF、契约违规是**驱动层**才能判定的情形，因此各有独立变体。
///
/// 五个后端（`sync` / `buffex` / `tokio` / `smol` / `compio`）都只返回本类型；
/// 各后端都是独立实现，不再在函数内部构造缓冲适配器，因此没有「初始化失败」
/// 这一类变体（D0 返工时移除了旧的 `Init` / `InitError`）。
///
/// # 错误分类
///
/// | 变体 | 何时出现 | 调用方建议 |
/// | --- | --- | --- |
/// | [`Self::Machine`] | 格式/语法错误、schema 语义错误 | 按格式层错误处理（带偏移） |
/// | [`Self::Io`] | 设备读写失败 | 按设备错误处理 |
/// | [`Self::Cancelled`] | 取消令牌触发 | 放弃本条消息，需要时重新构造 decoder |
/// | [`Self::UnexpectedEof`] | 消息未完成而对端关闭 | 视为截断/坏连接 |
/// | [`Self::Contract`] | 驱动与状态机契约不符 | 驱动/状态机 bug，不应出现 |
///
/// # Examples
///
/// ```
/// use abs_denco::driver::DriverError;
///
/// let cancelled: DriverError<core::convert::Infallible, core::convert::Infallible> =
///     DriverError::Cancelled;
/// assert!(cancelled.is_cancelled());
/// assert!(!cancelled.is_unexpected_eof());
///
/// let eof: DriverError<core::convert::Infallible, core::convert::Infallible> =
///     DriverError::UnexpectedEof { sum: 7usize };
/// assert!(eof.is_unexpected_eof());
/// assert_eq!(format!("{eof}"), "输入提前结束（EOF 前已消费 7 字节）");
/// ```
#[derive(Debug)]
pub enum DriverError<TyMachineErr, TyIoErr> {
    /// 状态机（格式）错误：原样携带 `read()` / `written()` / `sum()` 偏移。
    Machine(TyMachineErr),
    /// 设备/适配器错误：类型由设备决定，驱动不改写。
    Io(TyIoErr),
    /// 取消令牌触发：消息未完成，驱动已放弃。
    ///
    /// 异步驱动的方法本身不接收令牌；调用方通过返回类型的
    /// `abs_cancel::TrMayCancel::may_cancel_with` 选择取消路径。被取消时
    /// decoder/encoder（及 compio 的调用方缓冲）随 future 一起释放，**不能
    /// 续读/续写**；重试需要重新构造 decoder/encoder（D0 面向「一连接一条消息」）。
    Cancelled,
    /// 输入在消息完成前结束（对端关闭 / 文件截断）。
    ///
    /// `sum` 是状态机在 EOF 前累计消费的字节数。`TrDecodeMachine::feed` 没有
    /// end-of-input 信号，状态机无法自行产生「UnexpectedEof」，因此由驱动在
    /// EOF 处合成（不改动既有 machine trait）。
    UnexpectedEof {
        /// EOF 前状态机累计消费的字节数。
        sum: usize,
    },
    /// 驱动与状态机的契约被破坏（例如状态机报告的 `read` 超过段长、窗口已满却
    /// 零进展，或调用方给了空窗口/空缓冲但消息仍需输入）。正常情况不应出现，
    /// 出现即说明状态机或驱动有 bug（空窗口属于调用方误用）。
    Contract,
}

impl<TyMachineErr, TyIoErr> DriverError<TyMachineErr, TyIoErr> {
    /// 是否是取消导致的失败。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::driver::DriverError;
    ///
    /// let err: DriverError<core::convert::Infallible, core::convert::Infallible> =
    ///     DriverError::Cancelled;
    /// assert!(err.is_cancelled());
    /// ```
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// 是否是输入提前结束。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::driver::DriverError;
    ///
    /// let err: DriverError<core::convert::Infallible, core::convert::Infallible> =
    ///     DriverError::UnexpectedEof { sum: 0usize };
    /// assert!(err.is_unexpected_eof());
    /// ```
    pub const fn is_unexpected_eof(&self) -> bool {
        matches!(self, Self::UnexpectedEof { .. })
    }
}

impl<TyMachineErr, TyIoErr> fmt::Display for DriverError<TyMachineErr, TyIoErr>
where
    TyMachineErr: fmt::Display,
    TyIoErr: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Machine(err) => write!(f, "状态机错误：{err}"),
            Self::Io(err) => write!(f, "设备错误：{err}"),
            Self::Cancelled => f.write_str("操作被取消令牌取消"),
            Self::UnexpectedEof { sum } => {
                write!(f, "输入提前结束（EOF 前已消费 {sum} 字节）")
            }
            Self::Contract => f.write_str("驱动与状态机契约不符"),
        }
    }
}

// 不覆写 `source()`：`Error::source` 的返回类型要求 `'static` 的错误对象，而驱动
// 错误的两个泛型参数不保证 `'static`（例如带 arena 生命周期的状态机错误）。
// 需要错误链的调用方可以直接 match `Machine` / `Io` 取内层错误。
impl<TyMachineErr, TyIoErr> core::error::Error for DriverError<TyMachineErr, TyIoErr>
where
    TyMachineErr: core::error::Error,
    TyIoErr: core::error::Error,
{
}
