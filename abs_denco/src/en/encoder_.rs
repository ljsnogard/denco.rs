use super::{error_::TrEncodeError, machine_::TrEncodeMachine};

/// 类型 `T` 数据的 sans-io 编码器。
///
/// 编码器只提供状态机，不直接接触 IO，也不持有错误实例；同一 `T` 的不同
/// 格式/策略对应不同的编码器具体类型（例如 `mp_denco` / `json_denco` 各自的类型）。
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
    type Machine<'a>: TrEncodeMachine<Error = Self::Error> where Self: 'a;

    /// 获取与当前编码器绑定的状态机。
    fn machine(&mut self) -> Self::Machine<'_>;
}
