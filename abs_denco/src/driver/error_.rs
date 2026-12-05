//! 驱动层公共错误类型。
//!
//! 计划路径：`abs_denco::driver::{DriverError, InitError}`。本文件不依赖任何
//! 具体后端，`no_std` 可用（只用 `core`）。

use core::fmt;

/// 异步驱动初始化（构造内部缓冲适配器）失败的原因。
///
/// 只出现在 `driver::tokio` / `driver::compio` 的便捷入口：这些入口在函数内部
/// 用调用方给的环容量构造缓冲适配器，失败时无法把错误塞进设备错误类型。
/// 同步驱动与泛型 `driver::buffex` 永远不会产生本错误。
///
/// # Examples
///
/// ```
/// use abs_denco::driver::InitError;
///
/// let err = InitError::InvalidCapacity(3usize);
/// assert_eq!(format!("{err}"), "环容量 3 不在 buffex 允许的区间内");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// 环容量不在 buffex 允许的区间内（容量过小或非允许的取值）。
    InvalidCapacity(usize),
    /// compio 适配器必须在运行中的 compio runtime 内构造（后台泵需要 spawn）。
    NotInRuntime,
}

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCapacity(cap) => {
                write!(f, "环容量 {cap} 不在 buffex 允许的区间内")
            }
            Self::NotInRuntime => f.write_str("不在 compio runtime 内，无法构造驱动适配器"),
        }
    }
}

impl core::error::Error for InitError {}

/// 驱动层错误。
///
/// 泛型参数 `TyMachineErr` 是编码/解码状态机（格式层）的错误，`TyIoErr` 是
/// 设备/适配器的错误。驱动只负责**区分与转发**：
///
/// * 状态机错误原样携带（`Machine`）：它已实现 `TrDecodeError` /
///   `TrEncodeError`，带 `read()` / `written()` / `sum()` 偏移；
/// * 设备错误原样携带（`Io`）：类型由设备决定（如 `std::io::Error`、
///   `ConsumerError<usize>`）；
/// * 取消、EOF、契约违规是**驱动层**才能判定的情形，因此各有独立变体。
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
/// | [`Self::Init`] | 便捷入口构造适配器失败 | 检查容量 / 运行时上下文 |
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
    /// 被取消时 decoder/encoder 随 future 一起释放，**不能续读/续写**；重试需要
    /// 重新构造 decoder/encoder（D0 面向「一连接一条消息」）。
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
    /// 零进展）。正常情况不应出现，出现即说明状态机或驱动有 bug。
    Contract,
    /// 便捷入口构造内部适配器失败（容量非法 / 不在 compio runtime 内）。
    Init(InitError),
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
            Self::Init(err) => write!(f, "驱动初始化失败：{err}"),
        }
    }
}

// 不覆写 `source()`：`Error::source` 的返回类型要求 `'static` 的错误对象，而驱动
// 错误的两个泛型参数不保证 `'static`（例如带 arena 生命周期的状态机错误）。
// 需要错误链的调用方可以直接 match `Machine` / `Io` / `Init` 取内层错误。
impl<TyMachineErr, TyIoErr> core::error::Error for DriverError<TyMachineErr, TyIoErr>
where
    TyMachineErr: core::error::Error,
    TyIoErr: core::error::Error,
{
}
