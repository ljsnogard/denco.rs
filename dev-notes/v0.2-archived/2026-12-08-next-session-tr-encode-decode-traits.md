# 下一个会话的提示词：统一 `TrEncode` / `TrDecode` 入口（方案 B）

## 0. 任务与要求

- 仓库：`denco`；基线 `dev/v0.2.0`。
  - 若 PR #13（auto untagged）尚未合并，先合并或基于其分支并 rebase；本任务
    不依赖 auto untagged。
- 新建分支：`feat/tr-encode-decode-traits`。
- 必读 issue：[#14](https://github.com/ljsnogard/denco.rs/issues/14)。

用户的要求：

1. 采用方案 B：新增用户类型 trait `TrEncode` / `TrDecode`，上下文 trait
   `TrEncodeCtx` / `TrDecodeCtx`，统一「构造 `TrMessageEncoder` /
   `TrMessageDecoder` 的入口」，使 `T: TrEncode + TrDecode` 这样的泛型约束
   可以表达。
2. **不改宏生成的状态机**：parser/generator 的 state、事件/ack 处理、容器子机
   都不动；只解决入口构造的统一。
3. **不需要 serde 级易用性**：为了完成实际编解码，完全可以接受复杂的模板代码、
   包装类型或额外的 trait/辅助类型。

设计细节（trait 方法名、ctx 内容、allocator 如何表达、0/多个 allocator 的边界、
RPITIT 捕获等）**不在本提示词规定**；先读下面的架构与资料，在 issue #14 讨论
定稿后再实现（workspace AGENTS §0：设计决策走 issue）。

## 1. 开始前必做

1. `git status` / `git branch --show-current`；工作区不干净先停下问用户。
2. 完整读 issue #14（含评论，尤其方案 B 的决定与未决项）。
3. 读 `dev-notes/README.md` 的 issue 索引，确认本任务要跟进/关闭哪个 issue。
4. 读下面「架构速览」列出的代码与资料。不要凭印象设计。

## 2. 架构速览

denco v0.2 的三层：

- `abs_denco`：格式无关原语与机器 trait（`TrMessageDecoder` /
  `TrMessageEncoder`、`DecodeAction` / `EncodeAction`、`MessageConfig`）。
- `denco_macro`：把用户类型解析成 schema，生成**私有** parser/generator
  （实现上述机器 trait），并在用户类型上生成 inherent 方法
  `denco_decoder` / `denco_decoder_in` / `denco_encoder`（方案 A）。
- `mp_denco` / `json_denco`：format 产品机与 `MpDecoder` / `JsonDecoder` 等
  wrapper，持有 state 与 format 配置，把机器接到设备。

关键事实：

- `Encode` / `Decode` 宏**不实现用户类型 trait**；`denco_encoder` /
  `denco_decoder` 是 inherent 方法，返回 `impl TrMessageEncoder` /
  `impl TrMessageDecoder`。
- `TrMessageDecoder` / `TrMessageEncoder` 是**机器 trait**（由生成的私有类型
  实现），不是用户类型的 codec trait。
- 用户类型要先构造 parser/generator，format wrapper 再包住它；因此
  config / allocator 在构造时就进入 parser，这是与 serde「format 先有
  driver、再传给用户类型」的关键差异。
- allocator：0 / 1 / 多个参数的边界、`denco_decoder_in`、provider 机制见
  `denco_macro/src/schema_.rs` 与 `abs_denco/src/message/__alloc.rs`。
- 默认 auto untagged（#12/#13）没有改变上面的入口结构；它只改变生成的 enum
  表示。

## 3. 核心资料

dev-notes：

- [`2026-12-05-derive-user-entry.md`](2026-12-05-derive-user-entry.md)：方案 A
  的定稿；为什么 v0.2 拒绝用户类型工厂 trait、为什么用 RPIT + wrapper。
- [`2026-12-08-auto-untagged-derive.md`](2026-12-08-auto-untagged-derive.md)：
  最新 derive 表示（#12/#13）。
- [`2026-12-04-v0.2-design.md`](2026-12-04-v0.2-design.md) 中消息层/derive
  相关段落。
- v0.1 的旧 trait（已删除，仅作历史参考）：
  `git show ce5519b:abs_denco/src/en/encodable_.rs`、
  `git show ce5519b:abs_denco/src/de/decodable_.rs`；删除提交 `78e3388`。

代码（不要凭印象）：

- `abs_denco/src/message/{decoder_,encoder_,config_,mod}.rs`；
- `denco_macro/src/schema_.rs`（`TypeSchema`、`allocator_params_`、
  `decode_*_params_` / `*_bounds_`）；
- `denco_macro/src/decode_.rs`（`build_decode_entry_tokens_`、
  `expand_struct_decode_` / `expand_enum_decode_` /
  `expand_untagged_decode_` 的入口收尾）；
- `denco_macro/src/encode_.rs`（`expand_*_encode_` 的入口收尾）；
- `mp_denco/src/message/wrapper_.rs`、`json_denco/src/message/wrapper_.rs`：
  wrapper 如何持有 parser/generator、state 与 config；
- 现有测试：`mp_denco/tests/untagged_derive_.rs`（入口与 generic allocator 的
  用法）、`denco_macro/tests/derive_sansio_.rs`（derive 生成物行为）。

## 4. 验收（用户要求）

- 能写 `fn f<T: TrEncode + TrDecode>(...)` 并用 `T` 构造编码/解码机器；
- derive 覆盖的类型（含 0 / 1 allocator、untagged 等）按设计实现；
- **既有 wire 字节、状态机 arms、容器子机 wiring 不变**；现有测试全绿；
- `cargo test --workspace`、`--all-features`、`clippy --workspace
  --all-targets --all-features -D warnings`、`cargo doc`、
  `format_use_imports.py --check` 全绿；
- 设计边界（如 allocator 个数、泛型用户类型、`U16OrStr<S>` 的 leaf trait、
  RPITIT 限制）在 issue #14 明确记录。

## 5. 明确不做

- 不改宏生成的状态机 / wire / 子机 wiring；
- 不支持非 allocator 的泛型用户类型（`Wrapper<T: TrDecode>` 的 derive）；
  本任务只让泛型函数能约束具体 derive 类型，泛型 derive 另开 issue；
- 不把 `U16OrStr<S>` 硬套进用户类型 trait：`S` 是叶子字符串 view，需要单独的
  leaf/string payload trait（另开 issue）；本任务不碰 mptp_wire；
- 不恢复 v0.1 的 GAT/ctx API；不引入 `unsafe`。

## 6. 交付

- 先更新 issue #14 的设计（含取舍与边界），再小步实现：traits/ctx → derive
  impls → 测试/文档；
- 更新 `denco_macro/src/lib.rs` 与相关 dev-notes；
- PR 目标 `dev/v0.2.0`，正文用 dsh badge，写 `Closes #14`；未准备好前不要推送。
