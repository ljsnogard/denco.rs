//! 用户类型层的格式上下文（解码方向）。

use alloc::{alloc::Global, vec::Vec};

use abs_str::String;

use super::{error_::TrDecodeError, machine_::TrDecodeMachine, value_::TrDecodeValue};

/// 用户类型层的格式上下文（解码方向）。
///
/// 它回答两件事：
///
/// 1. 结构体在某个格式里长什么样：容器头、字段头、容器尾，各自是独立的
///    [`TrDecodeMachine`]，可以跨多次 `feed` 续读；
/// 2. 某个字段类型对应的子解码器是什么：由 [`TrDecodeValue`] 提供。
///
/// 上下文由格式 crate 实现（例如 JSON / MessagePack），derive 生成的代码只引用
/// 本 trait，因此不会出现格式类型名。
///
/// # 字段类型闭集
///
/// 第一版只支持 `u64`、`abs_str::String<Global>`、`Vec<u8, Global>`。集合写在
/// 本 trait 的 where 子句里，而不是只写在 derive 生成物里：Rust 不允许 impl 给
/// GAT 或方法加比 trait 声明更严的约束（E0276），否则派生对象的字段槽无法命名。
/// 新增字段类型时要同步扩展这里。
///
/// # 状态归属
///
/// 上下文只保存配置；结构体 token 的进度在 `BeginStruct` / `FieldHead` /
/// `EndStruct` 里，子解码器的进度在各自的 [`TrDecoder::Machine`](crate::de::TrDecoder::Machine) 里。父机不
/// 共享 token 状态，因此 [`sub_ctx`](Self::sub_ctx) 可以为嵌套用户类型生成独立
/// 的上下文。
///
/// # 错误
///
/// 子状态机的错误由父机接住后交给 [`rebase_decode`](Self::rebase_decode)
/// 重定位，父机不直接构造格式错误。
pub trait TrDecodeCtx: Sized
where
    Self: TrDecodeValue<u64, <Self as TrDecodeCtx>::Error>
        + TrDecodeValue<String<Global>, <Self as TrDecodeCtx>::Error>
        + TrDecodeValue<Vec<u8, Global>, <Self as TrDecodeCtx>::Error>,
{
    /// 本格式的解码错误类型；所有 token 机器与子解码器都用它。
    type Error: TrDecodeError;

    /// 结构体头部 token 机器。
    type BeginStruct: TrDecodeMachine<Error = Self::Error>;

    /// 创建结构体头部 token 机器；`fields` 是结构体字段数量。
    ///
    /// 实现可以用它校验格式里的长度头（例如 MessagePack array/map 的条目数）。
    fn begin_struct(&self, fields: usize) -> Self::BeginStruct;

    /// 字段头 token 机器（分隔符、字段名、冒号等，由格式决定）。
    type FieldHead: TrDecodeMachine<Error = Self::Error>;

    /// 创建第 `index` 个字段的字段头 token 机器；`name` 是 Rust 字段名。
    ///
    /// 位置模式可以忽略 `name`；命名模式可以校验读到的字段名。
    fn field_head(&self, index: usize, name: &'static str) -> Self::FieldHead;

    /// 结构体尾部 token 机器。
    type EndStruct: TrDecodeMachine<Error = Self::Error>;

    /// 创建结构体尾部 token 机器。
    fn end_struct(&self) -> Self::EndStruct;

    /// 为嵌套用户类型创建独立上下文：复制配置，清空 token 状态。
    fn sub_ctx(&self) -> Self;

    /// 把子状态机的错误重定位到父输入坐标。
    ///
    /// `parent_read` 是父机本次 `feed` 在子调用之前已经读取的字节数；
    /// `parent_sum` 是父机在子调用开始前的累计读取量，包含本次已读取的部分。
    /// 实现应保持与现有格式错误 `rebase_` 相同的语义：
    /// `read = parent_read + 子错误 read`，
    /// `sum = parent_sum + 子错误 read`。
    fn rebase_decode(&self, err: Self::Error, parent_read: usize, parent_sum: usize)
    -> Self::Error;
}
