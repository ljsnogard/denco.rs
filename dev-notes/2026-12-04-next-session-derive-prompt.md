# 下一个工作会话提示词：格式无关的 sans-io 用户类型 derive

## 0. 仓库与基线

仓库：`/root/projects/me.noli/old-cantare/denco`
当前分支：`feat/v0.2-basic-types-probe`
基线：当前 HEAD（至少包含 `198271f`；不是旧的 `c9fc0ad`）。
先执行 `git status`；不要回滚用户改动。

## 1. 必读

- `dev-notes/2026-12-04-format-layer-definition.md`
- `dev-notes/2026-12-04-split-and-allocator.md`
- `dev-notes/2026-12-03-format-param-and-output-ownership.md`
- `abs_denco/src/en/*`、`abs_denco/src/de/*`
- `json_denco/src/{en,de,format_}.rs`、`mp_denco/src/{en,de,format_}.rs`
- `json_denco/tests/sansio_.rs`、`json_denco/tests/async_runtime_.rs`、
  `mp_denco/tests/sansio_.rs`、`mp_denco/tests/async_runtime_.rs`
- `denco_macro/src/lib.rs` 与 v0.1 归档中的 derive 实现，仅作参考

## 2. 当前设计事实与术语

`dev-notes/v0.2-api-hierarchy.md` 把用户类型层定义为 **Packer（打包器）** 与
**Reformer（重组器）**：

- Packer：为一个 Rust 用户类型提供「打包到任意目标」的能力；
- Reformer：从一个数据源提供「重组成指定 Rust 用户类型」的能力；
- 它们是用户类型层的概念，不是某个具体格式的 encoder/decoder。

本轮应把 Packer/Reformer 作为 `TrEncoder<T>` / `TrDecoder<T>` 的子类型或扩展
trait 来实现；derive 生成的是用户类型层的 Packer/Reformer，而不是 JSON/MP 的
低层 encoder/decoder。`TrEncoder<T>` / `TrDecoder<T>` 仍是单值 codec 的基础
trait。

serde 的类比：derive 生成 `Serialize` / `Deserialize`，它不知道 JSON、bincode
还是 MessagePack；具体格式由 `Serializer` / `Deserializer` 提供。denco 的
derive 同理：生成 Packer/Reformer，具体格式由 encoder/decoder + `FormatCtx`
提供。derive 不认识 JSON/MP 不是缺陷，是必须保持的边界。

- `TrEncoder<T>`：`type Error`、`type Machine<'a>: TrEncodeMachine`、
  `fn machine(&mut self)`。encoder/decoder 是调用方直接接触的对象，保存输入、
  输出目标、allocator、format 上下文与持久状态；不实现 `feed`。
- `TrEncodeMachine::feed(&mut self, tx: &mut [u8])` 是唯一推进入口。
- `TrDecoder<T>`：`type Output: Borrow<T>`、`fn try_into_output(self)`；
  `TrDecodeMachine::feed(&[u8])`。
- 同一 `T` 可以有多个 encoder/decoder；它们可以共享同一个 machine 类型。
- 解码器有三种输出所有权：decoder 自持、arena + handle
  （`String<&Arena>`、`Box<T, &Arena>`、`&mut T` 等）、零拷贝借用输入。
- format-layer 是每个格式 crate 自己的 `FormatCtx`；类型 machine 借用它，
  调用 token 级方法。`TrFormat` marker 已删除。
- 当前已实现基础类型：`u64`、`str`、`[u8]`、`[u64]`。JSON/MP 的 token 语法
  已在 format-layer 中。
- 字符串有 span/sink 两条路径；borrowing decoder 要求 token 在一次 `feed` 中，
  跨窗口返回 `NotContiguous`。
- 同步/异步驱动只接触 machine，不接触 format-layer；`needed == 0` 表示不确定。

## 3. 目标

探索并实现「格式无关的、基于 sans-io 的用户自定义类型 derive」：

给定

```rust
#[derive(DencoEncode, DencoDecode)]
struct Sample {
    id: u64,
    name: String,
    data: Vec<u8>,
}
```

derive 生成的 Packer/Reformer 与 machine 必须：

1. 能被 JSON 和 MessagePack 共用（derive 代码不出现 `Json`/`Mp` 字样）；
2. 同步和异步驱动共用同一个 machine；
3. 支持 1 字节窗口的增量推进；
4. 解码支持 owned、arena handle、borrowing 三种输出策略中至少 owned；
5. 不采用 serde 式递归 Visitor 调用栈。

## 4. 必须先解决的设计问题

### 4.1 Packer/Reformer 与子 encoder/decoder 的构造

derive 生成 Packer/Reformer；它需要为每个字段创建子 codec：

```text
SamplePacker / SampleReformer
  field 0: 子 packer/reformer for u64
  field 1: 子 packer/reformer for String
  field 2: 子 packer/reformer for Vec<u8>
```

问题不是「derive 不知道 JSON 还是 MP」——serde derive 也不知道，这是正确边界。
问题是 Packer/Reformer 这一层如何以格式无关的方式取得「字段类型对应的子
Packer/Reformer 工厂」：

- Packer/Reformer 是否作为 `TrEncoder<T>` / `TrDecoder<T>` 的 subtrait
  （例如 `TrPacker<T>: TrEncoder<T>`、`TrReformer<T>: TrDecoder<T>`）？
- 子对象由谁创建：`TrPacker` / `TrReformer` 的关联工厂、独立的
  `TrEncodeValue` / `TrDecodeValue` trait，还是格式 crate 提供的
  `FormatCtx` 上的语义方法？
- derive 生成的代码只依赖格式无关的 Packer/Reformer 契约；具体格式 crate
  提供实现/适配器。
- 需要保证子对象能返回各自的 machine，父 machine 反复 `feed` 推进。

候选方向（按优先级评估，不预设结论）：

1. Packer/Reformer 作为 `TrEncoder<T>` / `TrDecoder<T>` 的 subtrait，附带
   「为字段类型构造子对象」的关联能力；
2. 独立的类型层 trait `TrEncodeValue` / `TrDecodeValue`，由格式 crate 实现，
   derive 只引用它们；
3. 给 `TrEncoder<T>` / `TrDecoder<T>` 增加最小工厂 trait；
4. 如果以上都不可行，再讨论是否需要在 Packer/Reformer 层引入格式上下文。

先写清 `TrPacker` / `TrReformer` 的 trait 形状、子对象构造时序和格式 crate 的
适配点，再写代码。不要直接把 JSON/MP 类型写进 derive。

### 4.2 状态机组合

- 结构体阶段：`Fields(index)` / `Done`；每个字段有子状态；
- 字段子状态机由子 Packer/Reformer（其底层仍是 encoder/decoder）提供，父 machine 反复 `feed`；
- 不能递归调用 `encode()`/`decode()` 完成整值；
- 父 machine 要能处理子 machine 的 `Progress`/`Success`、错误重定位和
  `needed` 提示；
- 字段之间的分隔符/字段名由 format-layer 提供，不由 derive 写死。

### 4.3 输出所有权

- `String` / `Vec<u8>` 字段在 owned decoder 下如何写入？
- arena handle 下如何构造字段 handle 并最终组装结构体？
- borrowing 下字段可能借用输入，结构体本身如何持有这些借用？
- 错误中途发生时，已构造字段如何 drop？
- 结构体 `Output` 是否可以是 `&'alloc mut Sample` / arena handle？先确定
  owned 路径，再讨论 arena/borrow。

特别注意：**字段 Reformer 的 `Output` 不一定等于用户字段类型**。例如

```text
TrDecoder<str> 的 Output = abs_str::String<A>，不是 std::string::String
TrDecoder<[u8]> 的 Output = Vec<u8, A>
```

derive 必须解决「字段输出 → 用户字段类型」的转换/约束：

- 要求用户字段类型就是 `abs_str::String<Global>` / `Vec<u8, Global>`？
- 还是引入 `TrDecodeInto<T>` / `From` 转换，允许 `String` 字段？
- 转换发生在字段完成时还是整个结构体完成时？
- arena/borrow 输出下转换是否仍然成立？

这是本轮必须给出结论的第二个阻塞点。

### 4.4 命名/位置模式

- JSON/MP 都可能有 named/positional 字段模式；
- derive 不能假设字段名一定写入；
- 字段名是 format-layer 的 token，不是 derive 直接写的字节；
- 先做固定字段顺序，再讨论按名匹配/未知字段。

### 4.5 宏与 trait 的边界

- `denco_macro` 生成 Packer/Reformer 类型与 machine 状态，还是只生成
  `TrPacker` / `TrReformer` 的 impl；
- Packer/Reformer 与 `TrEncoder<T>` / `TrDecoder<T>` 的关系：subtype、
  companion trait，还是具体实现包装；
- 生成类型如何命名、放在哪个模块、如何避免污染用户命名空间；
- 是否要求用户类型实现某个 marker/访问 trait；
- 泛型、生命周期、`?Sized` 字段、`Option` 暂不展开。

## 5. 本轮建议范围

先做最小纵向切片：

1. `Sample { id: u64, name: String, data: Vec<u8> }`（或 `&str`/`[u8]` 字段）；
2. 固定字段顺序、named/positional 先选一种；
3. 只做 owned decoder 输出；
4. JSON 与 MP 各跑一遍；
5. 同步 1 字节驱动 + 异步驱动各跑一遍；
6. 再尝试 derive 宏生成，而不是手写状态机。

不在本轮：enum、map、Option、泛型、未知字段跳过、pretty、完整 JSON 转义。

## 6. 交付物

1. 设计 note：`dev-notes/<date>-derive-sans-io.md`，包含：
   - Packer/Reformer 的 trait 形状，以及它们与 `TrEncoder<T>` /
     `TrDecoder<T>` 的关系；
   - 子 Packer/Reformer 的构造方式与格式 crate 适配点；
   - machine 组合与字段阶段；
   - 输出所有权方案（至少 owned）；
   - derive 生成代码的结构；
   - 与 format-layer 的调用时序；
   - 需要用户拍板的公共 API 变化。
2. probe：
   - 手写 `Sample` 状态机，JSON/MP 双格式、sync/async、1 字节窗口；
   - 再用宏生成等价代码，比较生成物；
   - probe 可放 `.tmp/derive_probe/`，测试可用 `#[test]` + 中英双语注释。
3. 最终回复：设计摘要 + 生成代码示例 + 需要拍板的点 + 验证结果。

## 7. 约束

- 不改公共 trait 前先提出最小方案并等待确认；
- 不在核心状态机里使用 `async`/`.await`/运行时；
- 不在 derive 里写 JSON/MP 字节或类型名；
- 错误类型保留 `Json`/`Mp` 前缀；encoder/decoder/machine 不带格式前缀；
- 私有函数/字段以 `_` 结尾；`mod.rs` 只导出，不写逻辑，不使用 `*`；
- 测试用中英双语文档注释；
- 结束前跑：
  ```text
  cargo test --workspace
  cargo clippy --workspace --all-targets
  cargo doc -p abs_denco -p json_denco -p mp_denco --no-deps
  python3 ../format_use_imports.py --check abs_denco/src json_denco/src mp_denco/src
  ```

## 8. 关键提醒

derive 不应该知道 JSON/MP，这一点和 serde 一致。真正要先定清楚的是
**Packer/Reformer 层**：

- Packer/Reformer 作为 `TrEncoder<T>` / `TrDecoder<T>` 的子类型或扩展 trait；
- 字段子 Packer/Reformer 的格式无关构造方式；
- 格式 crate 如何提供具体实现/适配器，而不让 derive 引用格式类型。

不要先写宏再补这层抽象；先把 Packer/Reformer 的 trait 形状和调用时序写清楚。
