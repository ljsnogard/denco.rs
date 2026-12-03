//! 用户类型层的格式上下文（编码方向）。

use alloc::{alloc::Global, vec::Vec};

use abs_str::String;

use super::{error_::TrEncodeError, machine_::TrEncodeMachine, value_::TrEncodeValue};

/// 用户类型层的格式上下文（编码方向）。
///
/// 它回答两件事：
///
/// 1. 结构体在某个格式里长什么样：容器头、字段头、容器尾，各自是独立的
///    [`TrEncodeMachine`]，可以跨多次 `feed` 续写；
/// 2. 某个字段类型对应的子编码器是什么：由 [`TrEncodeValue`] 提供。
///
/// 上下文由格式 crate 实现（例如 JSON / MessagePack），derive 生成的代码只引用
/// 本 trait，因此不会出现格式类型名。
///
/// # 字段类型闭集
///
/// 第一版只支持 `u64`、`abs_str::String<Global>`、`Vec<u8, Global>`。集合写在
/// 本 trait 的 where 子句里，而不是只写在 derive 生成物里：Rust 不允许 impl 给
/// GAT 或方法加比 trait 声明更严的约束（E0276），否则派生对象的字段槽无法命名。
/// 新增 `i64` / `bool` / `f64` 等字段类型时要同步扩展这里。
///
/// # 状态归属
///
/// 上下文只保存配置；结构体 token 的进度在 `BeginStruct` / `FieldHead` /
/// `EndStruct` 里，子编码器的进度在各自的 [`TrEncoder::Machine`](crate::en::TrEncoder::Machine) 里。父机不
/// 共享 token 状态，因此 [`sub_ctx`](Self::sub_ctx) 可以为嵌套用户类型生成独立
/// 的上下文。
///
/// # 错误
///
/// 子状态机的错误由父机接住后交给 [`rebase_encode`](Self::rebase_encode)
/// 重定位，父机不直接构造格式错误。
pub trait TrEncodeCtx: Sized
where
    Self: TrEncodeValue<u64, <Self as TrEncodeCtx>::Error>
        + TrEncodeValue<String<Global>, <Self as TrEncodeCtx>::Error>
        + TrEncodeValue<Vec<u8, Global>, <Self as TrEncodeCtx>::Error>,
{
    /// 本格式的编码错误类型；所有 token 机器与子编码器都用它。
    type Error: TrEncodeError;

    /// 结构体头部 token 机器。
    type BeginStruct: TrEncodeMachine<Error = Self::Error>;

    /// 创建结构体头部 token 机器；`fields` 是字段数量。
    fn begin_struct(&self, fields: usize) -> Self::BeginStruct;

    /// 字段头 token 机器（分隔符、字段名、冒号等，由格式决定）。
    type FieldHead: TrEncodeMachine<Error = Self::Error>;

    /// 创建第 `index` 个字段的字段头 token 机器；`name` 是 Rust 字段名。
    ///
    /// 位置模式（例如 MessagePack array）可以忽略 `name` 并立即成功。
    fn field_head(&self, index: usize, name: &'static str) -> Self::FieldHead;

    /// 结构体尾部 token 机器。
    type EndStruct: TrEncodeMachine<Error = Self::Error>;

    /// 创建结构体尾部 token 机器。
    fn end_struct(&self) -> Self::EndStruct;

    /// 为嵌套用户类型创建独立上下文：复制配置，清空 token 状态。
    fn sub_ctx(&self) -> Self;

    /// 把子状态机的错误重定位到父输出坐标。
    ///
    /// `parent_written` 是父机本次 `feed` 在子调用之前已经写出的字节数；
    /// `parent_sum` 是父机在子调用开始前的累计写出量，包含本次已写出的部分。
    /// 实现应保持与现有格式错误 `rebase_` 相同的语义：
    /// `written = parent_written + 子错误 written`，
    /// `sum = parent_sum + 子错误 written`。
    fn rebase_encode(
        &self,
        err: Self::Error,
        parent_written: usize,
        parent_sum: usize,
    ) -> Self::Error;
}
