use super::{error_::TrEncodeError, machine_::TrEncodeMachine};

/// 类型 `T` 数据的 sans-io 编码器。
///
/// 编码器是调用方直接接触的对象，只保存输入引用、配置与编码状态；**不实现
/// `feed` 推进**。真正的状态推进由 [`TrEncodeMachine`] 实现。
///
/// 同一 `T`、同一种编码算法的多个编码器可以共用同一个 EncodeMachine：机器
/// 借用编码器持有的状态，而不是绑死在某个具体编码器类型上。机器不直接接触
/// IO，也不持有错误实例。
///
/// # allocator 约定
///
/// 基础类型的编码通常直接借用调用方的值，不需要分配。若某种格式在编码时需要
/// 暂存（例如需要转义的字符串片段、数字格式化缓冲），编码器应把分配器作为类型
/// 参数，并遵循与 [`TrDecoder`](crate::de::TrDecoder) 相同的三级约定：
/// `&'alloc Arena` 优先、持有 `Arena` 其次、`Global` 兜底。
///
/// 暂存缓冲属于编码器/上下文，不属于状态机；状态机只推进状态，不拥有可增长的
/// `Vec`。
pub trait TrEncoder<T>
where
    T: ?Sized,
{
    /// 本编码器产生的状态机的错误类型。
    ///
    /// 这里只是类型投影，供驱动写出返回类型；错误实例由
    /// [`TrEncodeMachine::feed`] 返回。
    type Error: TrEncodeError;

    /// 与当前编码器绑定的状态机。
    type Machine<'a>: TrEncodeMachine<Error = Self::Error>
    where
        Self: 'a;

    /// 获取与当前编码器绑定的状态机。
    fn machine(&mut self) -> Self::Machine<'_>;
}
