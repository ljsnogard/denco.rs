//! 用户类型层的解码能力。

use super::{ctx_::TrDecodeCtx, decoder_::TrDecoder};

/// 用户类型层的解码能力，由 `#[derive(Decode)]` 生成。
///
/// 本 trait 只负责「类型 → 格式无关的解码器对象」的构造；解码器对象本身实现
/// [`TrDecoder<Self>`]，驱动仍然只接触基础 trait。具体格式与配置由
/// `C: TrDecodeCtx` 决定，因此同一个用户类型可以同时被 JSON 与 MessagePack
/// 使用。
///
/// 与 `serde::Deserialize` 的类比：本 trait 不知道 JSON / MessagePack，只按固定
/// 字段顺序驱动上下文提供的结构体 token 与字段子解码器。与 serde 的差别是这里
/// 不采用递归 Visitor：生成的解码器是一个可以跨多次 `feed` 推进的状态机。
///
/// # 生成物约束
///
/// `Decoder` 类型会出现在本 trait 的 GAT 上，因此 derive 生成的辅助类型必须是
/// `pub`（可加 `#[doc(hidden)]`），否则会触发 E0446。
pub trait TrDecodable: Sized {
    /// 与 `Self` 绑定的格式无关解码器对象。
    type Decoder<C: TrDecodeCtx>: TrDecoder<Self>;

    /// 构造解码器；`ctx` 选择格式与配置。
    fn decode<C: TrDecodeCtx>(ctx: C) -> Self::Decoder<C>;
}
