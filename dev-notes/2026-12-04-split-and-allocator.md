# 基础类型拆分、命名与 allocator 三级约定

> **2026-12-04 第二轮修订**：第一版把 `feed_` 放在 Encoder/Decoder 里，只是让
> Machine 转发，这是错误的。Encoder/Decoder 是调用方直接接触的对象，只保存
> 输入/输出目标、allocator、配置与状态；**真正的状态推进必须在
> EncodeMachine/DecodeMachine 中**。同一 `T`、同一算法的多个编码器/解码器应
> 共用同一个 Machine 类型。下方相关段落已按此修正。

**结论（2026-12-04）**：`json_denco` / `mp_denco` 已按 `en/`、`de/` 拆分到
「一个基础类型一个文件」；公开的编码器/解码器/状态机类型不再带 `Json` / `Mp`
前缀；需要分配输出的解码器改为 `A: Allocator = Global` 泛型；Encoder/Decoder
只保存资源与持久状态，`feed` 推进由 Machine 实现，Machine 借用这些资源与状态，
因此同类型、同算法的多个 encoder/decoder 可以共用同一个 Machine。

---

## 1. 拆分结果

```text
json_denco/src/
  en/{mod,u64_,str_,bytes_,vec_u64_,array_prefix_}.rs
  de/{mod,u64_,str_,borrowing_str_,bytes_,vec_u64_,array_prefix_}.rs
mp_denco/src/
  en/{mod,u64_,str_,bytes_,vec_u64_,len_}.rs
  de/{mod,u64_,str_,borrowing_str_,bytes_,vec_u64_,len_}.rs
```

约定：

- `mod.rs` 只做 `mod` 声明与逐项 `pub use`，不存放逻辑，不使用 `*` 导出；
- 每个 Rust 基础类型（`u64`、`str`、`[u8]`、`[u64]`）各自一个文件；
- 同格式、同编码方向共享的小工具（JSON 数组前缀、MP 长度头、MP tag 读取）
  放在下划线结尾的私有 helper 文件，不塞回类型文件；
- 旧单体 `en.rs` / `de.rs`（以及 WIP 的 `en_.rs` / `de_.rs`）已删除，避免
  “两个实现同时存在”的歧义。

## 2. 命名

| 角色 | 命名 | 例子 |
| --- | --- | --- |
| 公开编码器 | `XxxEncoder` | `U64Encoder`、`StrEncoder`、`BytesEncoder`、`VecU64Encoder` |
| 公开解码器 | `XxxDecoder` | `U64Decoder`、`StrDecoder`、`BorrowingStrDecoder` |
| 状态机（推进器） | `XxxEncodeMachine` / `XxxDecodeMachine` | `StrEncodeMachine`、`VecU64DecodeMachine` |
| 内部阶段枚举 | `XxxStage` | `StrStage`、`ArrayStage`、`U64Stage` |
| 错误 | 保留 `Json` / `Mp` 前缀 | `JsonDecodeError`、`MpEncodeKind` |

关键点：

1. **Machine 负责推进，Encoder/Decoder 不实现 `feed`**。`StrDecodeMachine<'a, A>`
   借用 decoder 的输出目标（`String<A>`）与状态（阶段、进度、子状态）；所有
   阶段推进代码都在 machine 里。`StrEncoder` / `StrDecoder` 只保存资源与状态，
   并返回同一个 machine 类型；因此同一 `T` 的多个编码器/解码器可以共用
   `StrEncodeMachine` / `StrDecodeMachine`。
2. **Machine 与 MachineState 不混用**。不再出现“叫 Machine 的 struct 其实是
   状态数据”的情况；阶段数据统一叫 `...Stage`，机器只实现
   `TrEncodeMachine` / `TrDecodeMachine`。
3. 只有错误类型保留格式前缀，因为同名的 `JsonDecodeError` / `MpDecodeError`
   需要跨 crate 区分；编码器/解码器由所在 crate 自证格式。

## 3. allocator 三级约定

### 3.1 形态

需要分配输出的基础类型（`str`、`[u8]`、`[u64]`）统一写成：

```rust
pub struct StrDecoder<A: Allocator = Global> { value_: String<A>, .. }
pub struct BytesDecoder<A: Allocator = Global> { values_: Vec<u8, A>, .. }
```

按“借用优先、持有其次、Global 兜底”支持三种构造：

| 形态 | 构造 | 输出 | 生命周期 |
| --- | --- | --- | --- |
| 借用 arena | `StrDecoder::new_in(&arena)` | `String<&'arena A>` | 输出 ≤ arena |
| 借用可变 arena | `StrDecoder::new_in(&mut arena)` | `String<&'arena mut A>` | 输出独占 arena |
| 持有分配器 | `StrDecoder::new_in(alloc)` | `String<A>` | 输出拥有分配器句柄 |
| 默认回退 | `StrDecoder::new()` | `String<Global>` | 普通堆分配 |

`&'a A` / `&'a mut A` 的 `Allocator` 实现由标准库 blanket 提供；解码器不要求
`A: Clone`，也不调用 `A::default()`。`A = Global` 只是类型参数默认值，不是
隐藏分配路径。

### 3.2 为什么不用 `AllocFor` / `Ctx`

上一版指南曾计划用 `AllocFor<'a, A>` 从 `DecodeCtx` 投影 allocator。本轮改为
直接使用 `core::alloc::Allocator`，原因是：

1. 标准库已经提供 `&A` / `&mut A` 的 `Allocator` blanket，`&'a impl Allocator`
   本身就是 arena 抽象，不需要再包一层投影 trait；
2. 解码器是“一次消息一个对象”，allocator 属于对象类型，直接放进类型参数后
   输出类型 `String<A>` / `Vec<u8, A>` 可以自然携带它，不需要 `Ctx` 贯穿机器；
3. 三级回退可以用 `A = Global` 默认参数表达，构造点仍然只有 `new` /
   `new_in`，调用方无需理解额外 trait；
4. 机器只持 decoder 引用，allocator 不进入 `TrDecodeMachine` 签名，驱动不必
   命名分配器类型。

`AllocFor` 仍可能在未来的“用户类型/容器层”需要（例如一个结构体里混用多种
分配器），但基础类型层不再引入它。

### 3.3 解码器的三种输出所有权

同一个格式、同一个 `T` 可以同时存在多种 decoder，区别在于输出目标由谁持有。
decoder 必然**不自持 arena**，但可以：

| 模式 | 谁持有输出目标 | 当前例子 | 输出 |
| --- | --- | --- | --- |
| 1. decoder 自持 | decoder 自己分配/持有 | `StrDecoder<Global>` | `String<Global>` |
| 2. arena + handle | 调用方 arena 持有缓冲区，decoder 只持有 handle | `StrDecoder<&'a Arena>` | `String<&'a Arena>` |
| 3. 零拷贝 | 谁也不持有新目标，直接借用输入 | `BorrowingStrDecoder<'buf>` | `&'buf str` |

模式 2 里 decoder 持有的 `String<&'a Arena>` / `Vec<u8, &'a Arena>` 就是
「arena 给出的 handle」；它内部的指针指向 arena，decoder/输出都不拥有 arena
本身。`allocator_api` 稳定后，`Box<T, &'a Arena>`（以及标准库容器带
`&'a Arena` allocator 参数）也是现成的 handle；bumpalo 的 `Box<'a, T>`、
`&'a mut T`、bumplist_alloc 的 `Box<'a, T>` 都只是同一模式的不同 handle
形态。

共同约定：

- 每个 decoder 各自持有持久状态：`...DecodeState`；模式 3 的目标本身就是一个
  `Option<&'buf str>` 之类的句柄；
- encoder 拥有输入引用与持久状态：`...EncodeState`；
- machine 只借用这些字段（目标 + 状态），在 `feed` 中完成所有阶段推进；
  encoder/decoder 自身没有 `feed` 方法；
- `try_into_output(self)` 一次性把 decoder 的目标/handle 移出；模式 3 则移动
  借用的输入切片；
- 模式 1 用 `Global` 或任意自有 allocator；模式 2 必须把 arena 作为类型参数
  传入，decoder 绝不能自己创建 arena；
- 不再是「decoder 一律拥有输出目标」：模式 2/3 下 decoder 只持有 handle 或
  完全不持有目标。`[u8]` / `[u64]` 目前只有模式 1/2，模式 3 的
  `BorrowingBytesDecoder` / `BorrowingVecU64Decoder` 仍是 TODO。

不使用无 allocator 的 `Vec<u8>` 作为中间缓冲；MP `str` 用 `Vec<u8, A>` 收集
body，读完用 `abs_str::String::from_utf8_in` 转成 `String<A>`，再把
`String<A>` handle 交给输出。

### 3.4 Encoder 侧

当前基础类型编码器都直接借用调用方的值切片，或按数值逐位写出，不需要暂存
缓冲，因此没有 allocator 参数。约定仍然成立：一旦某个格式在编码时需要可增长
暂存（例如复杂转义/格式化缓冲），编码器按同一三级方式增加
`A: Allocator = Global`，缓冲归编码器，不归 machine。

## 4. 未决与后续

1. **JSON owned `str`**：当前只接受 ASCII 正文，非 ASCII 按非法语法处理；
   下一轮补完整 UTF-8 与 `\uXXXX` 转义，届时需要决定是边解析边写
   `String<A>`，还是用 `Vec<u8, A>` + 最终校验。
2. **Borrowing 解码器**：JSON/MP 的 `BorrowingStrDecoder` 仍要求整条字符串在
   一次 `feed` 的稳定切片里出现；跨段零拷贝需要更复杂的契约，暂不做。
3. **错误偏移**：子机器错误的 `shift_` 已改为 `rebase_`：父只重定位子错误本次
   `feed` 的 `read` / `written`，不再重复累加子状态机的历史累计量；JSON 数组
   溢出与 MP 数组非法 tag 已有绝对偏移回归测试。
4. **`Vec<T, A>` 的默认构造**：`Default` 只对 `A: Default` 提供，避免为借用
   arena 伪造默认值。
5. **编码器暂存**：如果后续实现 JSON 转义输出缓冲，再引入
   `EncodeBuffer<A>`，并把“缓冲属于 encoder”写进对应类型的文档。

## 5. 验证

- `cargo check --workspace --all-targets`：通过；
- `cargo test --workspace`：通过（JSON 17 项、MP 12 项、abs_denco 2 项）；
- `cargo clippy --workspace --all-targets`：无代码告警（仅 `abs_denco` 旧的
  未使用依赖 manifest 告警）；
- 集成测试用 `CountingAlloc` 覆盖 `&Arena`、`&mut Arena`、持有 `Arena` 三种
  分配器形态，并断言分配次数 ≥ 1；
- JSON 测试新增 `WrappedStrEncoder` / `WrappedStrDecoder`，直接断言同一 `T`
  的第二种 encoder/decoder 返回的 `Machine` 与基础实现是同一类型；
- `format_use_imports.py --check` 对 `abs_denco` / `json_denco` / `mp_denco`
  源码全部合规。


## 6. 同步/异步共用同一状态机的验证（第三轮）

`6631305` 删除的 `abs_denco/src/codec.rs` 里有一个 `mod _example`，用同一个
`MockDecoder` / `MockDecodeMachine` 分别被同步 `BufRead` 驱动和异步
`TrBuffRead` 驱动，证明 sans-io 核心不依赖执行模型。现在 `json_denco` /
`mp_denco` 已经用真实类型复现了这件事：

- `json_denco/tests/sansio_.rs`、`mp_denco/tests/sansio_.rs` 各包含一套
  同步/异步驱动：
  - 同步：`std::io::BufRead::fill_buf` + `consume`，`std::io::Write`；
  - 异步：`abs_buff::TrBuffRead::read_async` + 段提交，
    `abs_buff::TrBuffWrite::write_async` + 段提交；
  - 两端都只调用同一个 `TrEncoder::machine` / `TrDecoder::machine` 返回的
    `feed`，没有为 sync/async 分叉状态机，也没有动态分派。
- 覆盖当前所有已实现类型：`u64`、`str`、`[u8]`、`[u64]`（JSON 的 `[u8]` 是数字
  数组，MP 的 `[u8]` 是 `bin`）；`[u64]` 还覆盖了父状态机反复推进子状态机的
  路径。

### 运行时开销

第一次测量发现一个实际问题：很多机器的 `Progress.needed` 固定返回 `1`，
异步驱动于是每次只借 1 字节，1 KiB 字符串出现明显的逐字节轮询开销
（临时 release 探针：20k 次 1 KiB 往返，sync ≈ 215 ms，async ≈ 1105 ms）。
修正后：

- JSON `str` 编码正文返回剩余正文 + 收尾引号；
- MP `str` / `bin` 编码正文返回剩余正文；
- JSON 字符串/数组解码与 MP 数组解码在「剩余量未知」时返回 `0`（不确定），
  驱动按 `usize::MAX` 借窗口；
- 异步编码驱动把 `needed == 0` 解释为「借尽可能大」，与解码驱动一致；
- 数组编码器在元素正文长度未知时返回 `0`，避免固定 1 字节窗口。

修正后的临时 release 探针（非正式基准，仅用于判断数量级）：

| 场景 | sync | async |
| --- | --- | --- |
| 200k 次 5 字节 `"hello"` 编解码往返 | ≈ 66 ms | ≈ 49 ms |
| 20k 次 1 KiB 字符串编解码往返 | ≈ 215 ms | ≈ 173 ms |

两者使用同一状态机；异步侧没有中间 `Vec` 缓冲，直接写设备段，因此在这个
纯内存探针里不慢于同步侧。真实 IO 的成本由系统调用主导，状态机与驱动层的
分支开销可以忽略。正式基准应放到 `benches/`，用真实 socket/ring 再测。

### 仍存在的边界

- 异步编码驱动的 `commit_unchecked` 依赖 `abs_buff` 的段契约；如果设备返回
  短段，驱动会多次循环，语义正确但需要真实设备测试。
- 当前 `needed` 只是提示，不是正确性契约；状态机仍必须支持任意大小窗口
  （包括 1 字节）。
- 真实异步运行时下的取消、背压与零拷贝输出仍未覆盖。
