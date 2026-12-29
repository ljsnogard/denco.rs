//! owned 编码动作缓冲与重放 generator。
//!
//! [`FromInto`](super::FromInto) / [`TryFromInto`](super::TryFromInto) 的临时表示
//! 在 `encoder_with_ctx` 内构造并驱动子 generator 到 `Done`，把动作全部
//! [`EncodeAction::into_owned`] 后由本模块的可重放 generator 逐条发出。
//!
//! 重放是 sans-io 状态机：不预执行任何格式副作用，只重放子 generator 已经产生
//! 的语义动作；`next()` 在未 ack 前重复返回当前动作，`ack()` 推进游标。

use alloc::{collections::VecDeque, vec::Vec};
use core::marker::PhantomData;

use crate::message::{EncodeAck, EncodeAction, TagWidth, TrMessageEncoder};

use super::wire_::ack_for_action_;

/// 把子 generator 驱动到 `Done` 并缓冲全部 owned 动作。
///
/// `Fail` 动作原样缓冲并终止驱动：错误由产品机处理，之后不再发 `Done`。
/// 驱动只调用子 generator 的纯 `next` / `ack`，不预执行格式写入副作用。
pub(crate) fn collect_owned_actions_<'v, G>(mut generator: G) -> Vec<EncodeAction<'static>>
where
    G: TrMessageEncoder<'v>,
{
    let mut actions = Vec::new();
    loop {
        let action = generator.next();
        if matches!(&action, EncodeAction::Done) {
            break;
        }
        if matches!(&action, EncodeAction::Fail(_)) {
            actions.push(action.into_owned());
            break;
        }
        let Some(ack) = ack_for_action_(&action) else {
            // 防御分支：非 Done / Fail 的动作都应有 ack；没有则原样缓冲后停止。
            actions.push(action.into_owned());
            break;
        };
        actions.push(action.into_owned());
        generator.ack(ack);
    }
    actions
}

/// 重放已缓冲 owned 动作的 generator。
///
/// `next()` 返回队首动作的克隆（未 ack 前重复调用返回同一动作），`ack()` 弹出
/// 队首；队列耗尽后返回 [`EncodeAction::Done`]。`T` 仅标记逻辑源值类型，用于
/// [`TrMessageEncoder::Value`]。
pub(crate) struct OwnedActionsEncoder_<'v, T: ?Sized> {
    actions_: VecDeque<EncodeAction<'static>>,
    marker_: PhantomData<&'v T>,
}

impl<'v, T: ?Sized> OwnedActionsEncoder_<'v, T> {
    /// 用缓冲动作构造重放 generator。
    pub(crate) fn new_(actions: Vec<EncodeAction<'static>>) -> Self {
        OwnedActionsEncoder_ {
            actions_: VecDeque::from(actions),
            marker_: PhantomData,
        }
    }
}

impl<'v, T: ?Sized> TrMessageEncoder<'v> for OwnedActionsEncoder_<'v, T>
where
    T: 'v,
{
    type Value = T;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.actions_.front() {
            Some(action) => action.clone(),
            None => EncodeAction::Done,
        }
    }

    fn ack(&mut self, _ack: EncodeAck) {
        self.actions_.pop_front();
    }
}
