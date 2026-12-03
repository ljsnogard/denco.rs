//! 字段值层的编码工厂。

use super::{encoder_::TrEncoder, error_::TrEncodeError};

/// 把一个字段类型映射为格式相关的子编码器。
///
/// 本 trait 由格式 crate 为「格式上下文」实现；derive 生成的父状态机只按字段
/// 类型引用它，不会出现任何 JSON / MessagePack 类型。`E` 固定为上下文的错误
/// 类型，保证父机可以用同一个错误类型推进所有子对象。
///
/// 返回的子编码器必须自持格式状态：它会在父机的多次 `feed` 之间存活，不能借用
/// 上下文中可变的 token 状态。上下文只提供配置与工厂。
///
/// # 与 [`TrEncoder`] 的分工
///
/// [`TrEncoder<T>`] 是「一个已经构造好的单值编码器」；本 trait 是「按字段类型
/// 构造该编码器」的工厂。derive 生成的父机持有前者，通过后者懒创建。
pub trait TrEncodeValue<T: ?Sized, E: TrEncodeError> {
    /// 与该字段类型绑定的子编码器。
    type Encoder<'v>: TrEncoder<T, Error = E>
    where
        T: 'v;

    /// 为 `value` 创建一个子编码器。
    fn encode<'v>(&self, value: &'v T) -> Self::Encoder<'v>;
}
