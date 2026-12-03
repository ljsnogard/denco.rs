//! 字段值层的解码工厂。

use super::{decoder_::TrDecoder, error_::TrDecodeError};

/// 把一个字段类型映射为格式相关的子解码器。
///
/// 本 trait 由格式 crate 为「格式上下文」实现；derive 生成的父状态机只按字段
/// 类型引用它，不会出现任何 JSON / MessagePack 类型。`E` 固定为上下文的错误
/// 类型。
///
/// # `Output` 恰为字段类型
///
/// 第一版把 [`Decoder`](Self::Decoder) 的 `Output` 固定为 `T` 本身，因此父机
/// 在字段完成后直接得到字段值，不需要任何转换逻辑。owned 以外的输出模式
/// （arena handle、借用输入、混合输出）需要不同的 `T`，留给后续设计。
pub trait TrDecodeValue<T: Sized, E: TrDecodeError> {
    /// 与该字段类型绑定的子解码器。
    type Decoder: TrDecoder<T, Error = E, Output = T>;

    /// 创建一个空的子解码器。
    fn decode(&self) -> Self::Decoder;
}
