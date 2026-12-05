//! tokio 便捷驱动（feature = `driver-tokio`）。
//!
//! 内部复用 [`crate::driver::buffex`] 的泛型驱动 + `buffex_tokio_adapt`：
//! 调用方只给「tokio 设备 + 环容量 + 取消令牌」，环形缓冲适配器与收尾由本模块
//! 负责，不需要自己理解 `abs_buff`。
//!
//! # 命名提示
//!
//! 模块名与 `tokio` crate 同名：用户代码若 `use abs_denco::driver::tokio;`，该模块
//! 会遮蔽 extern crate `tokio` 的路径（`tokio::io::...` 将解析到驱动模块）。建议
//! 别名导入：`use abs_denco::driver::tokio as tokio_driver;`（本模块文档与测试均按
//! 此写法）。
//!
//! # 与 runtime 的关系
//!
//! * 适配器用**按需驱动**形态（`try_new`），**不 spawn** 任何任务；
//! * 驱动 future 不是 `Send`（内部段借用通过 GAT 投影），因此**不能**
//!   `tokio::spawn`；单连接顺序处理即可（「一连接一条消息」场景正好）；
//! * 与 runtime 种类无关：只要在 tokio 运行时内、设备实现
//!   [`tokio::io::AsyncRead`] / [`tokio::io::AsyncWrite`] 即可。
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
//! * [`encode`] 编码完成后 `flush_async`（保证环内数据真正写进设备），**不**关闭
//!   写半部；
//! * [`encode_close`] 在 flush 基础上 `close_async`（shutdown 写半部），对端读到
//!   EOF。
//!
//! 适配器的手动驱动形态在 `drop` 时**不会**把环内数据送进设备，因此收尾必须由
//! 本模块的入口显式完成；高级用户用 [`buffered_write`] 自行构造适配器时，也要
//! 自行调用 `TrBuffFlush::flush_async` / `close_async`（`adapt` 里可拿到适配器
//! 与它的错误类型）。
//!
//! # 设备细错
//!
//! 设备 IO 错误会在环层被包成 [`ConsumerError`] / [`ProducerError`]；需要原始
//! `std::io::Error` 时，高级用户经 [`adapt::BuffRead::take_error`] /
//! [`adapt::BuffWrite::take_error`] 取回（便捷入口会在内部消费设备，见各函数
//! 返回的 [`DriverError::Io`]）。

use core::future::Future;

use abs_buff::error::{TrTaggedError, WriteErrTag};
use abs_cancel::{TrCancellationToken, TrMayCancel};
use buffex_tokio_adapt::{BuffRead, BuffWrite, DefaultAllocConfig};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{de::TrDecoder, en::TrEncoder};

use super::{
    buffex_,
    error_::{DriverError, InitError},
};

pub use abs_cancel::{CancelledToken, NonCancellableToken};
pub use buffex_tokio_adapt as adapt;
pub use buffex_tokio_adapt::DefaultAllocConfig as AllocConfig;
pub use buffex_tokio_adapt::x_deps::buffex::ring::{ConsumerError, ProducerError};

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

/// 用 tokio 设备与环容量构造读端适配器（高级用法）。
///
/// 便捷入口 [`decode`] 内部就是「`buffered_read` + `driver::buffex::decode`」；
/// 需要自行控制适配器生命周期、`take_error` 或复用同一个适配器时用本函数。
///
/// # Errors
///
/// 环容量非法时返回 [`InitError::InvalidCapacity`]（`cap = 0` 或超过上限）。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::driver::tokio as driver_tokio;
/// use tokio::io::duplex;
///
/// let (_tx, rx) = duplex(16usize);
/// let _reader = driver_tokio::buffered_read(rx, driver_tokio::DEFAULT_RING_CAP).expect("容量合法");
/// ```
pub fn buffered_read<R>(reader: R, cap: usize) -> Result<BuffRead<R, DefaultAllocConfig>, InitError>
where
    R: AsyncRead + Unpin,
{
    BuffRead::<_, DefaultAllocConfig>::try_new(reader, cap, DefaultAllocConfig)
        .map_err(|err| InitError::InvalidCapacity(err.0))
}

/// 用 tokio 设备与环容量构造写端适配器（高级用法）。
///
/// 自行构造写端适配器时，**必须**在写完数据后显式 `flush_async` / `close_async`，
/// 否则环里的数据不会到达设备（手动驱动形态的 `drop` 不负责收尾）。
///
/// # Errors
///
/// 环容量非法时返回 [`InitError::InvalidCapacity`]。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::driver::tokio as driver_tokio;
/// use tokio::io::duplex;
///
/// let (tx, _rx) = duplex(16usize);
/// let _writer = driver_tokio::buffered_write(tx, driver_tokio::DEFAULT_RING_CAP).expect("容量合法");
/// ```
pub fn buffered_write<W>(
    writer: W,
    cap: usize,
) -> Result<BuffWrite<W, DefaultAllocConfig>, InitError>
where
    W: AsyncWrite + Unpin,
{
    BuffWrite::<_, DefaultAllocConfig>::try_new(writer, cap, DefaultAllocConfig)
        .map_err(|err| InitError::InvalidCapacity(err.0))
}

/// 从 tokio 读设备读取并解码**一条完整消息**。
///
/// `reader` 按值传入（例如 `UnixStream::into_split()` 的读半部）；内部按 `cap`
/// 构造环形缓冲适配器后复用 [`crate::driver::buffex::decode`]。成功返回 decoder
/// 的输出；被取消返回 [`DriverError::Cancelled`]；输入提前结束返回
/// [`DriverError::UnexpectedEof`]。
///
/// future 不是 `Send`（不能 `tokio::spawn`），在调用点 `.await` 即可。
///
/// # Errors
///
/// * [`DriverError::Machine`]：格式/状态机错误（带偏移）；
/// * [`DriverError::Io`]：设备/适配器错误（[`ReadIoError`]）；
/// * [`DriverError::Cancelled`]：取消令牌触发；
/// * [`DriverError::UnexpectedEof`]：输入提前结束；
/// * [`DriverError::Contract`]：驱动与状态机契约不符；
/// * [`DriverError::Init`]：`cap` 非法（[`InitError::InvalidCapacity`]）。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::{
///     de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
///     driver::tokio as driver_tokio,
/// };
/// use tokio::io::duplex;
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
/// #[tokio::main]
/// async fn main() {
///     let (_tx, rx) = duplex(16usize);
///     let () = driver_tokio::decode(
///         DoneDecoder,
///         rx,
///         driver_tokio::DEFAULT_RING_CAP,
///         driver_tokio::NonCancellableToken::new(),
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
    R: AsyncRead + Unpin,
    C: TrCancellationToken,
{
    async move {
        let mut buffered = buffered_read(reader, cap).map_err(DriverError::Init)?;
        buffex_::decode(decoder, &mut buffered, cancel).await
    }
}

/// 从 tokio 写设备编码一个值并 **flush**（不关闭写半部），返回累计字节数。
///
/// 编码侧 `T` 需要一次锚点（格式 wrapper 是 blanket 实现）：
/// `encode::<Record, _, _, _>(&mut encoder, writer, cap, token)`。
///
/// # Errors
///
/// 除 [`crate::driver::buffex::encode`] 的错误外，还可能返回
/// [`DriverError::Init`]（`cap` 非法）；flush 失败映射为
/// [`DriverError::Io`]，取消映射为 [`DriverError::Cancelled`]。
///
/// # Examples
///
/// ```no_run
/// use abs_denco::{
///     driver::tokio as driver_tokio,
///     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// };
/// use tokio::io::duplex;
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
/// #[tokio::main]
/// async fn main() {
///     let (tx, _rx) = duplex(16usize);
///     let n = driver_tokio::encode::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         tx,
///         driver_tokio::DEFAULT_RING_CAP,
///         driver_tokio::NonCancellableToken::new(),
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
    W: AsyncWrite + Unpin + 'a,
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

/// 从 tokio 写设备编码一个值、flush 并 **close**（shutdown 写半部），对端读到 EOF。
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
///     driver::tokio as driver_tokio,
///     en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
/// };
/// use tokio::io::duplex;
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
/// #[tokio::main]
/// async fn main() {
///     let (tx, _rx) = duplex(16usize);
///     driver_tokio::encode_close::<[u8], _, _, _>(
///         &mut EmptyEncoder,
///         tx,
///         driver_tokio::DEFAULT_RING_CAP,
///         driver_tokio::NonCancellableToken::new(),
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
    W: AsyncWrite + Unpin + 'a,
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
/// abs_buff 的 `ProducerError::Cancelled` 标签也是 `WriteErrTag::Closing`，所以这里
/// 直接看 `err_tag()` 的取消标签（`flush_async`/`close_async` 的取消由适配器产生）。
fn io_err_<TyMachineErr>(err: WriteIoError) -> DriverError<TyMachineErr, WriteIoError> {
    match err.err_tag() {
        WriteErrTag::Cancelled => DriverError::Cancelled,
        _ => DriverError::Io(err),
    }
}
