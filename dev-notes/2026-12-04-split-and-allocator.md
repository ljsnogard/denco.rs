# 基础类型拆分、命名与 allocator 三级约定

**结论**：基础类型按 `en/`、`de/` 目录和「一个类型一个文件」组织；公开的
encoder/decoder/machine 不带格式前缀；需要分配输出的 decoder 使用
`A: Allocator = Global` 类型参数；encoder/decoder 只保存资源与持久状态，
`feed` 推进由 machine 实现。

---

## 1. 模块与命名

```text
crates/json_denco/src/en/{mod,u64_,str_,bytes_,vec_u64_}.rs
crates/json_denco/src/de/{mod,u64_,str_,borrowing_str_,bytes_,vec_u64_}.rs
crates/mp_denco/src/en/{mod,u64_,str_,bytes_,vec_u64_}.rs
crates/mp_denco/src/de/{mod,u64_,str_,borrowing_str_,bytes_,vec_u64_}.rs
```

约定：

- `mod.rs` 只做 `mod` 声明与逐项 `pub use`，不存放逻辑，不使用 `*` 导出；
- 每个 Rust 基础类型各自一个文件；
- 跨类型共享的 helper 放在下划线结尾的私有文件；
- 公开类型命名：

| 角色 | 命名 | 例子 |
| --- | --- | --- |
| 编码器 | `XxxEncoder` | `U64Encoder`、`StrEncoder` |
| 解码器 | `XxxDecoder` | `U64Decoder`、`BorrowingStrDecoder` |
| 状态机 | `XxxEncodeMachine` / `XxxDecodeMachine` | `StrEncodeMachine` |
| 内部阶段 | `XxxStage` | `ArrayStage` |
| 错误 | 保留格式前缀 | `JsonDecodeError`、`MpEncodeKind` |

只有错误类型保留 `Json` / `Mp` 前缀，因为同名错误需要跨 crate 区分；格式由
具体 crate 的 encoder/decoder 类型自证。

## 2. Encoder/Decoder 与 Machine 的职责

- **Encoder/Decoder** 是调用方直接接触的对象：保存输入引用、输出目标、
  allocator、format 上下文和持久状态；不实现 `feed`。
- **Machine** 是推进器：借用 encoder/decoder 的状态与目标，实现
  `TrEncodeMachine::feed` / `TrDecodeMachine::feed`。
- 同一 `T`、同一算法的多个 encoder/decoder 可以返回同一个 machine 类型。
- `Machine` 与状态数据不混用：持久状态叫 `...EncodeState` / `...DecodeState`，
  阶段枚举叫 `...Stage`，machine 只借用它们。

## 3. allocator 三级约定

需要分配输出的基础类型（`str`、`[u8]`、`[u64]`）写成：

```rust
pub struct StrDecoder<A: Allocator = Global> { .. }
pub struct BytesDecoder<A: Allocator = Global> { .. }
```

| 形态 | 构造 | 输出 |
| --- | --- | --- |
| 借用 arena | `new_in(&arena)` | `String<&'arena A>` |
| 借用可变 arena | `new_in(&mut arena)` | `String<&'arena mut A>` |
| 持有分配器 | `new_in(alloc)` | `String<A>` |
| 默认回退 | `new()` | `String<Global>` |

- `&A` / `&mut A` 的 `Allocator` 实现由标准库 blanket 提供，不需要自定义
  `AllocFor` 投影 trait；
- decoder 不要求 `A: Clone`，不调用 `A::default()` 新建 arena；
- `Global` 只是类型参数默认值，不是隐藏分配路径。

## 4. 解码器的三种输出所有权

decoder 必然不自持 arena，但输出目标有三种持有方式；同一格式、同一 `T` 可以
并存多种 decoder。

| 模式 | 谁持有输出目标 | 例子 | 输出 |
| --- | --- | --- | --- |
| 1. decoder 自持 | decoder | `StrDecoder<Global>` | `String<Global>` |
| 2. arena + handle | 调用方 arena 持缓冲区，decoder 只持 handle | `StrDecoder<&'a Arena>` | `String<&'a Arena>` |
| 3. 零拷贝 | 不持有新目标，借用输入 | `BorrowingStrDecoder<'buf>` | `&'buf str` |

模式 2 的 handle 不限于容器：`String<&'a Arena>`、`Vec<u8, &'a Arena>`、
`Box<T, &'a Arena>`、bumpalo `Box<'a, T>`、`&'a mut T` 都属于同一模式。
decoder 只持有 handle，不拥有 arena。

共同约束：

- 每个 decoder 持有自己的持久状态与 format 状态；
- machine 只借用目标、状态和 format，不拥有它们；
- `try_into_output(self)` 一次性移出目标/handle；模式 3 移出借用的输入切片；
- 不使用无 allocator 的 `Vec<u8>` 作为中间缓冲；需要时使用 `Vec<u8, A>`。

`[u8]` / `[u64]` 目前只有模式 1/2；模式 3 的 borrowing decoder 仍是 TODO。

## 5. 编码器侧

当前基础类型编码器直接借用调用方值切片或按位写出，不需要可增长暂存缓冲，
因此没有 allocator 参数。若某格式需要可增长暂存，缓冲归 encoder（按同一
allocator 约定），不归 machine。

## 6. 错误偏移契约

子 machine 错误由父 machine 用 `rebase_` 重定位：

- 子错误的 `read` / `written` 是本次 `feed` 在当前子窗口中的消费/写入量；
- 父只把它加上父本次 `feed` 的前缀，不重复累加子状态机的历史累计量；
- `sum` 由父的累计量加子本次量得到。

这保证跨多次 `feed` 的子状态机错误仍报告绝对偏移。

## 7. 同步/异步驱动契约

- 同一 machine 同时服务同步和异步驱动；驱动只负责借窗口、提交消费/写入量；
- 同步：`BufRead::fill_buf` + `consume`、`Write`；
- 异步：`TrBuffRead::read_async` + 段提交、`TrBuffWrite::write_async` + 段提交；
- 状态机不感知 `async`/`Future`/运行时；
- `Progress.needed` 是提示：`0` 表示不确定，驱动应借尽可能大的窗口；非零表示
  建议的上界。`needed` 不是正确性契约，状态机必须支持任意窗口大小（含 1 字节）。

## 8. 当前边界

- 已实现类型：`u64`、`str`、`[u8]`、`[u64]`；JSON/MP 的 token 语法由各自
  format-layer 负责。
- 未实现：`i64`、`bool`、`f64`、`nil`、map、用户自定义类型 derive。用户类型层
  derive 的当前设计见 `2026-12-04-derive-sans-io.md`；本文的字节层约定仍有效。
- `[u8]` / `[u64]` 的模式 3 borrowing decoder 未实现。
- 用户类型/容器层的 allocator 投影（一个结构体混用多种分配器）仍是开放问题。
