# derive 自动 untagged（定稿于 #12）

一句话结论：eligible 的叶子 enum 由 denco_macro 在 schema 扫描阶段**自动**选择
untagged 表示；`#[denco(tagged)]` 是显式退回 tagged 的 opt-out，
`#[denco(untagged)]` 是「要求 untagged、不可行即编译错误」的严格标记。

- issue：[#12](https://github.com/ljsnogard/denco.rs/issues/12)
  「derive：显式无 tag 叶子 enum（`#[denco(untagged)]`）」。
- 实现分支：`feat/auto-untagged-derive`。
- 前置：#10 / `NeedValueOneOf`（token 层无 tag 叶子联合）。

## 为什么默认 auto

- 能否 untagged 是**类型性质**：宏扫描 variant 形态与 `TokenKind` 集合即可判定，
  不需要用户手写 parser，也不该只信用户的标记；
- 用户决定 accept 的 wire breaking 由用户负责：同一类型从 tagged 改成 untagged
  是显式类型/属性变化的结果，不是 denco 的隐式兜底；
- 默认 auto 符合 Rust 的 zero-cost 风格：没有额外 tag 字节，也不需要缓冲/回溯。

## 判定规则（schema 扫描）

eligible：

- 所有 variant 都是 unit 或 **单个 newtype payload**；
- payload 是 owned 叶子：标量、`String<A>`、`Vec<u8>`（Bytes）；
- 每个 variant 映射到不同 `TokenKind`；
- 非整数族 wire-disjoint：`String|Char`、`Bytes|U128|I128`、`F32|F64` 至多一个；
- 整数族允许重叠（`u16|u32` 等）：由 token 层按 `TokenKind` 收敛顺序/值域收敛。

不 eligible（auto 退回 tagged；显式 `#[denco(untagged)]` 时编译错误）：

- tuple / struct variant；
- `Option<...>` payload、借用 payload（`&'a str` / `&'a [u8]`）；
- 容器 / 用户类型 payload；
- 重复 kind 或非整数族重叠。

另外，以下属性表达 **tagged 意图**：auto 下直接退回 tagged，显式 untagged 时报错：

- variant 的 `#[denco(tag = ...)]`、`#[denco(rename = ...)]`、`#[denco(alias = ...)]`；
- 类型级显式 `#[denco(tag_width = ...)]`。

## 生成物

- 解码：`start()` 返回 `NeedValueOneOf { kinds: 各 variant kind 的并集 }`；
  `on_event` 按 `TokenEvent::Value { kind, value }` 构造 variant，
  `finish` 返回 enum；
- 编码：直接 `WriteValue` 写 payload，不写 enum 包裹 / variant tag；
- 复用现有 `denco_decoder` / `denco_decoder_in` 与 allocator provider；
- 无缓冲、无回溯、1 字节窗口可用。

## 后果

- **wire breaking**：auto 会让现有 eligible enum 从 `[tag, payload]` 变成裸
  payload；需要稳定 tagged 的类型必须写 `#[denco(tagged)]`。本仓库中
  `variant_repr` / `json_enum_unit_strict` / `VecElem` 等测试已显式 opt-out。
- `MpFormatConfig::enum_repr` 与 JSON enum 包裹配置对 untagged 类型不生效
  （表示在编译期确定）。
- `#10` 的非整数族边界不变：`String|Char` 等仍不做隐式 canonical 选择。

## 验证

- `crates/mp_denco/tests/untagged_derive_.rs`、`crates/json_denco/tests/untagged_derive_.rs`：
  默认无 tag 字节、整数重叠、`#[denco(tagged)]`、不可行退回 tagged、
  `#[denco(untagged)]`、allocator `_in`、`Vec<untagged enum>`、1 字节窗口。
- `crates/denco_macro/tests/ui/untagged_*_.rs`：重复 kind / 非叶子 payload /
  variant tag 冲突的编译错误快照。

## 下游

`mptp_wire` 的 `U16OrStr<S: TrStringView<str>>` 是泛型 payload，derive 需要具体
payload 形态；可以在下游定义 `HeaderKey<A>` 后 derive，或暂时保留手写
`KeyParser`（当前已能工作）。
