//! 用户类型层的编码能力。

use super::{ctx_::TrEncodeCtx, encoder_::TrEncoder};

/// 用户类型层的编码能力，由 `#[derive(Encode)]` 生成。
///
/// 本 trait 只负责「类型 → 格式无关的编码器对象」的构造；编码器对象本身实现
/// [`TrEncoder<Self>`]，驱动仍然只接触基础 trait。具体格式与配置由
/// `C: TrEncodeCtx` 决定，因此同一个用户类型可以同时被 JSON 与 MessagePack
/// 使用。
///
/// 与 `serde::Serialize` 的类比：本 trait 不知道 JSON / MessagePack，只把字段
/// 逐个交给上下文提供的子编码器与结构体 token。与 serde 的差别是这里不采用
/// 递归 Visitor：生成的编码器是一个可以跨多次 `feed` 推进的状态机。
///
/// # 生成物约束
///
/// `Encoder` 类型会出现在本 trait 的 GAT 上，因此 derive 生成的辅助类型必须是
/// `pub`（可加 `#[doc(hidden)]`），否则会触发 E0446。
pub trait TrEncodable: Sized {
    /// 与 `Self` 绑定的格式无关编码器对象。
    type Encoder<'v, C: TrEncodeCtx>: TrEncoder<Self>
    where
        Self: 'v;

    /// 为 `value` 构造编码器；`ctx` 选择格式与配置。
    fn encode<'v, C: TrEncodeCtx>(value: &'v Self, ctx: C) -> Self::Encoder<'v, C>;
}
