use core::borrow::Borrow;

use super::{
    error_::TrDecodeError,
    machine_::{TrBorrowingDecodeMachine, TrDecodeMachine},
};

/// 流式 sans-io 解码器。
///
/// 适用于 ring buffer / socket 等“输入切片随借随还”的设备：状态机不得保存
/// [`TrDecodeMachine::feed`] 得到的切片，输出只能是 owned 值或借用外部 arena
/// 的句柄。
///
/// 需要输出直接借用输入缓存的零拷贝场景请用 [`TrBorrowingDecoder`]。
pub trait TrDecoder<T>
where
    T: ?Sized,
{
    /// 解码失败时报告的错误；必须提供失败偏移。
    ///
    /// 这里只是类型投影，供驱动写出返回类型；错误实例由
    /// [`TrDecodeMachine::feed`] 返回。
    type Error: TrDecodeError;

    /// 与当前解码器绑定的状态机。
    type Machine<'a>: TrDecodeMachine<Error = Self::Error> where Self: 'a;

    /// 解码结果；可以是 owned 值，也可以是借用 decoder 类型上声明的外部 arena。
    type Output: Borrow<T>;

    /// 获取与当前解码器绑定的状态机。
    fn machine(&mut self) -> Self::Machine<'_>;

    /// 取出解码结果；尚未成功解码时把 decoder 原样返回。
    ///
    /// 本方法按值消费 decoder，因此“第二次取走”在类型上不存在。格式错误应通过
    /// 状态机的 [`TrDecodeMachine::feed`] 返回，而不是在这里返回。
    ///
    /// # Errors
    ///
    /// 状态机尚未到达 `Success` 时返回 `Err(self)`。
    fn try_into_output(self) -> Result<Self::Output, Self> where Self: Sized;
}

/// 零拷贝 sans-io 解码器。
///
/// 输入必须是一段活到 `'buf` 的稳定切片（mmap、驱动方缓存、整条消息）。状态机
/// 可以保存 [`TrBorrowingDecodeMachine::feed`] 得到的切片，[`Self::Output`] 也
/// 可以直接借用它；调用方必须在输出使用结束前保证输入不被覆盖或释放。
///
/// 流式设备（ring buffer、socket）请用 [`TrDecoder`]。
pub trait TrBorrowingDecoder<'buf, T>
where
    T: ?Sized,
{
    /// 解码失败时报告的错误；必须提供失败偏移。
    type Error: TrDecodeError;

    /// 与当前解码器绑定的状态机。
    type Machine<'a>: TrBorrowingDecodeMachine<'buf, Error = Self::Error>
    where
        Self: 'a;

    /// 解码结果，可以借用 `'buf` 的输入缓存。
    type Output: 'buf + Borrow<T>;

    /// 获取与当前解码器绑定的状态机。
    fn machine(&mut self) -> Self::Machine<'_>;

    /// 取出解码结果；尚未成功解码时把 decoder 原样返回。
    ///
    /// # Errors
    ///
    /// 状态机尚未到达 `Success` 时返回 `Err(self)`。
    fn try_into_output(self) -> Result<Self::Output, Self> where Self: Sized;
}
