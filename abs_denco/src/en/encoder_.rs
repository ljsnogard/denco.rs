use super::machine_::TrEncodeMachine;

/// 类型 `T` 数据的 sans-io 编码器。
///
/// 编码器只提供状态机，不直接接触 IO；同一 `T` 的不同格式/策略对应不同的
/// 编码器具体类型（例如 `mp_denco` / `json_denco` 各自的类型）。
pub trait TrEncoder<T>
where
    T: ?Sized,
{
    /// 与当前编码器绑定的状态机。
    type Machine<'a>: TrEncodeMachine where Self: 'a;

    /// 获取与当前编码器绑定的状态机。
    fn machine(&mut self) -> Self::Machine<'_>;
}
