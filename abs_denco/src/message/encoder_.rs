//! 复合层编码机器 trait。

use super::{EncodeAck, EncodeAction, TagWidth};

/// 用户类型编码 generator 的公共契约：每类型一个 cursor/状态机。
///
/// # 生命周期契约
///
/// [`EncodeAction<'v>`](EncodeAction) 借用用户值，`'v` 是 generator 的输入
/// 生命周期；format token 层必须在该动作完成（`ack`）前用完借用。
///
/// # 与产品机的分工
///
/// generator 逐条产生动作（真实 cursor/状态机），**不得预生成动作序列**；
/// 产品机把动作翻译成字节写入，并在完成后用 [`EncodeAck`] 回报，generator 据此
/// 推进 cursor。generator 不感知窗口、偏移与 IO。
///
/// # A 风格子机组合
///
/// 父机静态持有 `Option<子机>`；子机返回 [`EncodeAction::Done`] 时父机拦截并切换
/// 自己的收尾动作（例如发 `WriteFieldEnd`），`Done` 不上抛给产品机。
pub trait TrMessageEncoder<'v> {
    /// 本状态机编码的源值类型（与 [`TrMessageDecoder::Output`](super::TrMessageDecoder::Output) 对称）。
    ///
    /// format wrapper（如 `MpEncoder` / `JsonEncoder`）仅实现 `TrEncoder<G::Value>`，
    /// 从而让驱动层自动从 generator 推断源类型并在编译期拦截错配。
    type Value: ?Sized;

    /// 该类型字段 key 的固定宽度。
    const TAG_WIDTH: TagWidth;

    /// 产生下一个编码动作。
    fn next(&mut self) -> EncodeAction<'v>;

    /// 接收上一个动作的完成回报，推进 cursor。
    fn ack(&mut self, ack: EncodeAck);
}
