//! 复合层解码机器 trait。

use super::{DecodeAction, TagWidth, TokenEvent, TrMessageError};

/// 用户类型解码 parser 的公共契约：每类型一个状态机。
///
/// # 生命周期契约
///
/// [`TokenEvent`] 里的借用（`VariantName` / `FieldKey::Name` / `ValueRef`）
/// 只在本次 [`on_event`](TrMessageDecoder::on_event) 调用内有效；实现不得把
/// 借用保存进状态或槽，需要保留时必须在 `on_event` 内拷贝到自有槽。
///
/// # A 风格子机组合
///
/// 父机静态持有 `Option<子机>`（无 dyn、无堆分配）；子机返回
/// [`DecodeAction::Done`] 时父机拦截、通过
/// [`finish`](TrMessageDecoder::finish) 取回 `Output` 后继续自己的收尾。
/// `Done` 是复合层内部信号，不上抛给 format 产品机。
///
/// # 与产品机的分工
///
/// parser 不感知窗口、偏移与 IO：产品机（format crate）把 token 事件喂进来，
/// 把动作翻译成 token 读取，并在错误处附加绝对偏移。
pub trait TrMessageDecoder {
    /// 解码产物。
    type Output;

    /// 该类型字段 key 的固定宽度。
    const TAG_WIDTH: TagWidth;

    /// 首个动作（尚未消费任何 token 前）。
    fn start(&self) -> DecodeAction;

    /// 消费一个语义 token，返回下一步动作。
    ///
    /// # Errors
    ///
    /// schema 语义错误（未知/重复/缺失字段、未知 variant、类型不符、容器计数
    /// 不符）返回 [`TrMessageError`]；错误不带偏移，由产品机附加。
    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError>;

    /// 取走解码结果；协议未完成时把 parser 原样归还。
    ///
    /// 缺字段等语义错误已在 `on_event` 的 `StructEnd` 处上报，因此这里的
    /// `Err` 只表示「协议未走到 `Done`」。
    ///
    /// # Errors
    ///
    /// parser 未到达 `Done`（即未成功产出 `Output`）时返回 `Err(self)`。
    fn finish(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}
