//! 异步后端共用的「取消令牌 ↔ 设备原生 future」竞速工具。
//!
//! `tokio` / `compio` 的设备读写 future 由对应 runtime 提供，**不实现**
//! `abs_cancel::TrMayCancel`，因此无法直接 `.may_cancel_with(...)`。本模块用
//! [`core::future::poll_fn`] 在**安全代码**内做一次竞速：同一个 poll 里先查令牌的
//! `cancellation()` future，再 poll 设备 future；令牌先就绪就丢弃设备 future 并
//! 返回 [`CancelWon`]。
//!
//! 两个 runtime 对「丢弃未完成的 IO future」都作了安全承诺：
//! tokio 的 `AsyncReadExt::read` 等是取消安全的（多数字节不会丢）；compio 的
//! 完成式 future 在 `drop` 时向 runtime 发起取消，缓冲区由 runtime 持有到操作真正
//! 结束，因此不会出现「缓冲区被释放、内核仍在写」的悬垂。
//!
//! 本模块只与「取消」有关，与 IO 形态无关，故被两个独立实现共享；它不是驱动
//! 代码复用的入口（各 runtime 的驱动循环仍各自实现）。

use core::{future::Future, task::Poll};

use abs_cancel::TrCancellationToken;

/// 取消令牌先于设备 future 就绪的标记。
///
/// 只用于把 [`cancel_or_`] 的两种返回（设备输出 / 取消）区分开，驱动层会把它
/// 映射为 [`DriverError::Cancelled`](super::DriverError::Cancelled)。
#[derive(Clone, Copy, Debug)]
pub(crate) struct CancelWon;

/// 让设备原生 future 与取消令牌的 `cancellation()` future 竞速。
///
/// 返回 `Ok(future 的输出)` 表示设备 future 先完成；返回 `Err(CancelWon)` 表示
/// 令牌先触发——此时设备 future 被丢弃（即取消该次 IO 等待）。令牌用
/// `child_token()` 派生，避免把调用方令牌的所有权移进竞速。
///
/// # 取消语义
///
/// 每个 poll 先检查取消信号，保证「令牌已触发时不会再等待设备」；设备 future
/// 被丢弃时不会产生 panic。`NonCancellableToken` 的 `cancellation()` 永远 pending，
/// 因此竞速退化为直接等待设备。
pub(crate) async fn cancel_or_<F, C>(future: F, cancel: &C) -> Result<F::Output, CancelWon>
where
    F: Future,
    C: TrCancellationToken + ?Sized,
{
    let mut cancel_fut = core::pin::pin!(cancel.child_token().cancellation());
    let mut future = core::pin::pin!(future);
    core::future::poll_fn(move |cx| {
        if cancel_fut.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(CancelWon));
        }
        if let Poll::Ready(output) = future.as_mut().poll(cx) {
            return Poll::Ready(Ok(output));
        }
        Poll::Pending
    })
    .await
}
