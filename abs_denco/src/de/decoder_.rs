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
///
/// # 与状态机的分工
///
/// 解码器是调用方直接接触的对象，保存输出目标（`String` / `Vec`）、allocator
/// 与解码状态；**不实现 `feed` 推进**。真正的字节推进由
/// [`TrDecodeMachine`] 完成。机器借用解码器的目标缓冲与状态，因此同一 `T`、
/// 同一种解码算法的多个解码器可以共用同一个 DecodeMachine。
///
/// # 解码输出的三种所有权
///
/// 同一格式、同一 `T` 可以并存多种 decoder，区别是输出目标由谁持有：
///
/// 1. **decoder 自持**：decoder 分配并持有 `String` / `Vec`，成功后再把目标
///    移出；
/// 2. **arena + handle**：调用方传入 arena，decoder 只持有 arena 给出的
///    handle（例如 `String<&'alloc Arena>`、`Vec<u8, &'alloc Arena>`、
///    `Box<'alloc, T>`、`&'alloc mut T`），arena 本身不在 decoder 内；
/// 3. **零拷贝**：decoder 不持有新目标，输出直接借用输入，对应
///    [`TrBorrowingDecoder`]。
///
/// 「decoder 不自持 arena」是三种模式的共同前提；decoder 可以自持输出目标，
/// 也可以只持 handle 或完全不持目标。机器只借用 decoder 的目标与状态。
///
/// # allocator 约定
///
/// 具体解码器若需要为 `String` / `Vec` / 其它容器分配内存，应把分配器作为
/// 类型参数，默认值取 `Global`：
///
/// ```text
/// pub struct StrDecoder<A: Allocator = Global> { ... }
/// ```
///
/// 按“借用优先、持有其次、Global 兜底”的顺序支持三种形态：
///
/// 1. `A = &'alloc Arena` 或 `&'alloc mut Arena`：解码器借用外部 arena，输出
///    `String<&'alloc Arena>` / `String<&'alloc mut Arena>`，与 arena 同寿。
///    这是流式/arena 场景的零额外分配形式；
/// 2. `A = Arena`：解码器直接持有分配器句柄，输出 `String<A>`；适用于可移动、
///    可共享的 arena 句柄（例如 bump 分配器的轻量句柄）；
/// 3. `A = Global`：不提供 arena 时的默认回退。
///
/// 分配器属于**解码器类型**，不进入本 trait 的签名。驱动只通过
/// [`Self::Output`](TrDecoder::Output) 使用结果，不需要命名分配器类型。
///
/// 解码器还拥有输出的暂存位置（例如字符串的 `String<A>`）；状态机只应持有
/// 进度与必要的游标，不应在机器里另攒一份输出缓冲。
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
    type Machine<'a>: TrDecodeMachine<Error = Self::Error>
    where
        Self: 'a;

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
    fn try_into_output(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}

/// 零拷贝 sans-io 解码器。
///
/// 输入必须是一段活到 `'buf` 的稳定切片（mmap、驱动方缓存、整条消息）。状态机
/// 可以保存 [`TrBorrowingDecodeMachine::feed`] 得到的切片，[`Self::Output`] 也
/// 可以直接借用它；调用方必须在输出使用结束前保证输入不被覆盖或释放。
///
/// # 跨窗口契约
///
/// 零拷贝输出是**单个连续** `&'buf T`，因此一个 token 必须完整落在一次 `feed`
/// 的切片里。若 token 被拆到多个窗口，format 层会返回
/// `NotContiguous`（具体错误类型由格式 crate 定义），而不是把片段当成成功；
/// 调用方应改用 owned/arena decoder 的 sink 路径。borrowing decoder 不是
/// “窗口累积器”，不要用多个 `feed` 去拼一个 span。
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
    fn try_into_output(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}
