# v03-probe

v0.3 设计草稿的最小验证工程：验证目标类型参数化的 codec trait、叶子/通用容器
适配器、allocator 组合、编码输出所有权约束，以及从记录值重放到静态子机。
设计背景见 [`../../2026-12-30-v0.3-codec-adapters.md`](../../2026-12-30-v0.3-codec-adapters.md)。

本实验是独立 Cargo workspace，不参与仓库 workspace 构建。它通过相对路径依赖：

- `../../../crates/abs_denco`（消息协议、codec 机器与 allocator 工具）
- `../../../crates/json_denco`（JSON wrapper）

## 验证内容

`src/main.rs` 通过一组局部同形 trait 与手写机器验证：

1. `TrEncode<T: ?Sized = Self>` / `TrDecode<T = Self>` 的默认目标参数；
2. 叶子适配器（`Port` 在 wire 上用 `U32`）；
3. 通用序列适配器 `Seq<A>`、`SeqIn<A>` 的静态嵌套组合；
4. 现有 `JsonEncoder` / `JsonDecoder` 与 1 字节窗口下的往返；
5. 自定义 `TestAlloc` 下 Global 子上下文与同 allocator 子上下文；
6. 中立记录值（`RecVal`）按子机 `DecodeAction` 重放，以及同一记录值失败后重试。

`src/bin/owned_new_ok.rs` 演示“`next()` 返回借用 self 的动作”能让适配器持有临时
字符串，但设计上仍不足以覆盖现有格式产品机跨 `feed` 持有 `ChainWriter<'v>` 的
问题；`src/bin/owned_old_fail.rs` 是对照的预期编译失败例子。

## 运行

```text
# 正向验证（全部断言通过）
cd dev-notes/experiments/v03-probe
cargo run --offline --bin v03-probe

# 正向但“仅证明生命周期方向”的探针
cargo run --offline --bin owned_new_ok

# 负向探针：预期报 lifetime error；它不是回归，默认不编译
cargo check --offline --features negative-probe --bin owned_old_fail
```

`owned_old_fail` 只在 `negative-probe` feature 下作为 bin 编译，因此普通的
`cargo run` / `cargo check` 不会因这个故意失败的示例中断。

## 结果边界

- 已验证：上述静态子机/适配器/allocator/重放机制，wire 字节与 1 字节窗口往返。
- **未验证**（设计稿已列出，需在后续实现/实验中继续）：真实的
  `Value`/`DecodeAny` 动态协议与 JSON/MP 产品机集成、完整 Recording、Layer、
  `initial_value` 派生生成、`denco-derive` 宏展开。
