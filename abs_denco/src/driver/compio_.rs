//! compio 便捷驱动（feature = `driver-compio`）。
//!
//! 内部复用 [`crate::driver::buffex`] 的泛型驱动 + `buffex_compio_adapt`：
//! 调用方只给「compio 设备 + 环容量 + 取消令牌」，环形缓冲适配器与收尾由本模块
//! 负责，不需要自己理解 `abs_buff`。
//!
//! # 命名提示
//!
//! 模块名与 `compio` crate 同名：用户代码若 `use abs_denco::driver::compio;`，该模块
//! 会遮蔽 extern crate `compio` 的路径（`compio::io::...` 将解析到驱动模块）。建议
//! 别名导入：`use abs_denco::driver::compio as compio_driver;`（本模块文档与测试均
//! 按此写法）。
//!
//! # 与 runtime 的关系（与 tokio 的关键差异）
//!
//! * compio 适配器**构造时 spawn 后台泵**，因此 [`buffered_read`] /
//!   [`buffered_write`] 必须在运行中的 compio runtime 内调用，否则返回
//!   [`InitError::NotInRuntime`]；
//! * 适配器与泵 `!Send`、绑定本线程 runtime，不能跨 runtime 移动；
//! * 设备被移入后台泵，因此要求设备 `'static`；
//! * 本模块自身**不 spawn** 上层任务（除适配器自身的后台泵）；需要并发编排
//!   （例如测试里同时跑服务端/客户端）由调用方用 `compio::runtime::spawn` 负责。
//!
//! # 取消（AGENTS #4）
//!
//! [`decode`] / [`encode`] / [`encode_close`] 都接收任意
//! [`TrCancellationToken`]；解码/编码等待、flush、close 全部可取消，令牌触发时
//! 返回 [`DriverError::Cancelled`]。被取消时 decoder/encoder 随 future 一起释放，
//! 不能续读/续写。
//!
//! # 收尾语义
//!
//! 段 drop 只提交进环，不等于写进设备：必须显式 `flush_async` / `close_async`。
//! [`encode`] 内置 `flush_async`；[`encode_close`] 内置 `close_async`
//! （`shutdown` 写半部，对端读到 EOF）。

use core::future::Future;

use abs_cancel::{TrCancellationToken, TrMayCancel};
use buffex_compio_adapt::{BuffRead, BuffWrite, DefaultAllocConfig, TryNewError};
use compio::io::{AsyncRead, AsyncWrite};

use crate::{de::TrDecoder, en::TrEncoder};

use super::{
    buffex_,
    error_::{DriverError, InitError},
};

pub use abs_cancel::{CancelledToken, NonCancellableToken};
pub use buffex_compio_adapt as adapt;
pub use buffex_compio_adapt::DefaultAllocConfig as AllocConfig;
pub use buffex_compio_adapt::TryNewError as AdapterInitError;
pub use buffex_compio_adapt::x_deps::buffex::ring::{ConsumerError, ProducerError};

/// 读侧设备/适配器错误类型（buffex 环的消费端错误）。
pub type ReadIoError = ConsumerError<usize>;
/// 写侧设备/适配器错误类型（buffex 环的生产端错误）。
pub type WriteIoError = ProducerError<usize>;

/// 默认环容量（字节）。
///
/// 只影响内部环形缓冲的大小：越大单次搬运越多、吞吐越高；不改变语义。容量必须
/// 在 buffex 允许的区间内（`1..=MAX`），否则 [`buffered_read`]/[`buffered_write`]
/// 返回 [`InitError::InvalidCapacity`]。
pub const DEFAULT_RING_CAP: usize = 8192usize;

/// 把适配器构造错误映射为驱动初始化错误。
fn init_err_(err: TryNewError) -> InitError {
    match err {
        TryNewError::InvalidCapacity(cap) => InitError::InvalidCapacity(cap),
        TryNewError::NotInRuntime => InitError::NotInRuntime,
    }
}

/// 用 compio 设备与环容量构造读端适配器（高级用法）。
///
/// **必须在 compio runtime 内调用**（适配器构造即 spawn 后台泵）；便捷入口
/// [`decode`] 内部就是「`buffered_read` + `driver::buffex::decode`」。
///
/// # Errors
///
/// * [`InitError::InvalidCapacity`]：环容量非法（`cap = 0` 或超过上限）；
/// * [`InitError::NotInRuntime`]：当前线程没有运行中的 compio runtime。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::driver::compio as compio_driver;
///
/// #[compio::main]
/// async fn main() {
///     let _reader = compio_driver::buffered_read(
///         compio::io::null(),
///         compio_driver::DEFAULT_RING_CAP,
///     )
///     .expect("在 compio runtime 内且容量合法");
/// }
/// ```
pub fn buffered_read<R>(reader: R, cap: usize) -> Result<BuffRead<R, DefaultAllocConfig>, InitError>
where
    R: AsyncRead + 'static,
{
    BuffRead::<_, DefaultAllocConfig>::try_new(reader, cap, DefaultAllocConfig).map_err(init_err_)
}

/// 用 compio 设备与环容量构造写端适配器（高级用法）。
///
/// **必须在 compio runtime 内调用**；自行构造写端适配器时，**必须**在写完数据后
/// 显式 `flush_async` / `close_async`，否则环里的数据不会到达设备。
///
/// # Errors
///
/// 同 [`buffered_read`]。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::driver::compio as compio_driver;
///
/// #[compio::main]
/// async fn main() {
///     let _writer = compio_driver::buffered_write(
///         compio::io::null(),
///         compio_driver::DEFAULT_RING_CAP,
///     )
///     .expect("在 compio runtime 内且容量合法");
/// }
/// ```
pub fn buffered_write<W>(
    writer: W,
    cap: usize,
) -> Result<BuffWrite<W, DefaultAllocConfig>, InitError>
where
    W: AsyncWrite + 'static,
{
    BuffWrite::<_, DefaultAllocConfig>::try_new(writer, cap, DefaultAllocConfig).map_err(init_err_)
}

/// 从 compio 读设备读取并解码**一条完整消息**。
///
/// `reader` 按值传入（例如 `UnixStream::into_split()` 的读半部，必须 `'static`）；
/// 内部按 `cap` 构造环形缓冲适配器后复用 [`crate::driver::buffex::decode`]。成功
/// 返回 decoder 的输出；被取消返回 [`DriverError::Cancelled`]；输入提前结束返回
/// [`DriverError::UnexpectedEof`]。
///
/// future 不是 `Send` 且适配器绑定本线程 runtime；在调用点 `.await` 即可。
///
/// # Errors
///
/// * [`DriverError::Machine`]：格式/状态机错误（带偏移）；
/// * [`DriverError::Io`]：设备/适配器错误（[`ReadIoError`]）；
/// * [`DriverError::Cancelled`]：取消令牌触发；
/// * [`DriverError::UnexpectedEof`]：输入提前结束；
/// * [`DriverError::Contract`]：驱动与状态机契约不符；
/// * [`DriverError::Init`]：容量非法或不在 compio runtime 内。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::{
///     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
///     driver::compio as compio_driver,
/// };
///
/// struct DoneDecoder;
///
/// impl TrDecoder<()> for DoneDecoder {
///     type Error = core::convert::Infallible;
///     type Machine<'a>
///         = DoneMachine
///     where
///         Self: 'a;
///     type Output = ();
///
///     fn machine(&mut self) -> Self::Machine<'_> {
///         DoneMachine
///     }
///
///     fn try_into_output(self) -> Result<(), Self> {
///         Ok(())
///     }
/// }
///
/// struct DoneMachine;
///
/// impl TrDecodeMachine for DoneMachine {
///     type Error = core::convert::Infallible;
///
///     fn feed(&mut self, _rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
///         Ok(DecodeMachineStatus::Success { read: 0, sum: 0 })
///     }
/// }
///
/// #[compio::main]
/// async fn main() {
///     let () = compio_driver::decode(
///         DoneDecoder,
///         compio::io::null(),
///         compio_driver::DEFAULT_RING_CAP,
///         compio_driver::NonCancellableToken::new(),
///     )
///     .await
///     .expect("零长消息无需输入");
/// }
/// ```
// 公开入口保持普通 `fn`（组装内部的可取消 future），不写成 `async fn`：取消令牌
// 是显式入参、所有 await 点可取消（AGENTS #4）。
#[allow(clippy::manual_async_fn)]
pub fn decode<D, T, R, C>(
    decoder: D,
    reader: R,
    cap: usize,
    cancel: C,
) -> impl Future<Output = Result<D::Output, DriverError<D::Error, ReadIoError>>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: AsyncRead + 'static,
    C: TrCancellationToken,
{
    async move {
        let mut buffered = buffered_read(reader, cap).map_err(DriverError::Init)?;
        buffex_::decode(decoder, &mut buffered, cancel).await
    }
}

/// 从 compio 写设备编码一个值并 **flush**（不关闭写半部），返回累计字节数。
///
/// 编码侧 `T` 需要一次锚点（格式 wrapper 是 blanket 实现）：
/// `encode::<Record, _, _, _>(&mut encoder, writer, cap, token)`。
///
/// # Errors
///
/// 除 [`crate::driver::buffex::encode`] 的错误外，还可能返回
/// [`DriverError::Init`]（容量非法 / 不在 runtime 内）；flush 失败映射为
/// [`DriverError::Io`]，取消映射为 [`DriverError::Cancelled`]。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::{
///     driver::compio as compio_driver,
///     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// };
///
/// struct EmptyEncoder;
///
/// impl TrEncoder<[u8]> for EmptyEncoder {
///     type Error = core::convert::Infallible;
///     type Machine<'a>
///         = EmptyMachine
///     where
///         Self: 'a;
///
///     fn machine(&mut self) -> Self::Machine<'_> {
///         EmptyMachine
///     }
/// }
///
/// struct EmptyMachine;
///
/// impl TrEncodeMachine for EmptyMachine {
///     type Error = core::convert::Infallible;
///
///     fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
///         Ok(EncodeMachineStatus::Success { written: 0, sum: 0 })
///     }
/// }
///
/// #[compio::main]
/// async fn main() {
///     let n = compio_driver::encode::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         compio::io::null(),
///         compio_driver::DEFAULT_RING_CAP,
///         compio_driver::NonCancellableToken::new(),
///     )
///     .await
///     .expect("编码");
///     assert_eq!(n, 0usize);
/// }
/// ```
// 公开入口保持普通 `fn`（组装内部的可取消 future），不写成 `async fn`：取消令牌
// 是显式入参、所有 await 点可取消（AGENTS #4）。
#[allow(clippy::manual_async_fn)]
pub fn encode<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: W,
    cap: usize,
    cancel: C,
) -> impl Future<Output = Result<usize, DriverError<E::Error, WriteIoError>>> + 'a
where
    T: ?Sized,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + 'static,
    C: TrCancellationToken + 'a,
{
    async move {
        // flush 用子令牌：`cancel` 会被移动进 `buffex_::encode`。
        let flush_src = cancel.child_token();
        let mut buffered = buffered_write(writer, cap).map_err(DriverError::Init)?;
        let sum = buffex_::encode::<T, E, _, _>(encoder, &mut buffered, cancel).await?;
        buffered
            .flush_async()
            .may_cancel_with(flush_src)
            .await
            .map_err(io_err_)?;
        Ok(sum)
    }
}

/// 从 compio 写设备编码一个值、flush 并 **close**（shutdown 写半部），对端读到 EOF。
///
/// 与 [`encode`] 的唯一差别是收尾用 `close_async`；「一连接一条消息」的 demo
/// 用它标记响应结束。编码侧 `T` 锚点写法同 [`encode`]。
///
/// # Errors
///
/// 同 [`encode`]；`close` 失败同样映射。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::{
///     driver::compio as compio_driver,
///     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// };
///
/// struct EmptyEncoder;
///
/// impl TrEncoder<[u8]> for EmptyEncoder {
///     type Error = core::convert::Infallible;
///     type Machine<'a>
///         = EmptyMachine
///     where
///         Self: 'a;
///
///     fn machine(&mut self) -> Self::Machine<'_> {
///         EmptyMachine
///     }
/// }
///
/// struct EmptyMachine;
///
/// impl TrEncodeMachine for EmptyMachine {
///     type Error = core::convert::Infallible;
///
///     fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
///         Ok(EncodeMachineStatus::Success { written: 0, sum: 0 })
///     }
/// }
///
/// #[compio::main]
/// async fn main() {
///     compio_driver::encode_close::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         compio::io::null(),
///         compio_driver::DEFAULT_RING_CAP,
///         compio_driver::NonCancellableToken::new(),
///     )
///     .await
///     .expect("编码并关闭");
/// }
/// ```
// 公开入口保持普通 `fn`（组装内部的可取消 future），不写成 `async fn`：取消令牌
// 是显式入参、所有 await 点可取消（AGENTS #4）。
#[allow(clippy::manual_async_fn)]
pub fn encode_close<'a, T, E, W, C>(
    encoder: &'a mut E,
    writer: W,
    cap: usize,
    cancel: C,
) -> impl Future<Output = Result<usize, DriverError<E::Error, WriteIoError>>> + 'a
where
    T: ?Sized,
    E: TrEncoder<T> + 'a,
    W: AsyncWrite + 'static,
    C: TrCancellationToken + 'a,
{
    async move {
        // close 用子令牌：`cancel` 会被移动进 `buffex_::encode`。
        let close_src = cancel.child_token();
        let mut buffered = buffered_write(writer, cap).map_err(DriverError::Init)?;
        let sum = buffex_::encode::<T, E, _, _>(encoder, &mut buffered, cancel).await?;
        buffered
            .close_async()
            .may_cancel_with(close_src)
            .await
            .map_err(io_err_)?;
        Ok(sum)
    }
}

/// 把适配器的写侧错误映射为驱动错误：取消令牌触发 → `Cancelled`，其余 → `Io`。
///
/// compio 适配器的 `flush_async` / `close_async` 在取消时返回
/// `ProducerError::Cancelled`，与「设备已关闭」的 `ProducerError::Closing` 是不同
/// 变体，因此这里直接按变体区分。
fn io_err_<TyMachineErr>(err: WriteIoError) -> DriverError<TyMachineErr, WriteIoError> {
    match err {
        ProducerError::Cancelled => DriverError::Cancelled,
        other => DriverError::Io(other),
    }
}
