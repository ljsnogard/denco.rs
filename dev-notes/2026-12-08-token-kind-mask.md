# 叶子级无 tag 联合：`TokenKindMask` + `NeedValueOneOf`（定稿于 #10）

一句话结论：叶子值的「多选一」用显式 `TokenKindMask` 表达，token 层按格式首
字节 / 首字符把候选收敛到唯一 concrete kind 后复用既有 leaf codec；v1 只承诺
wire-disjoint 候选集，不引入 `DecodeAny`、不回溯、不缓冲整值。

- issue：[#10](https://github.com/ljsnogard/denco.rs/issues/10)
  「叶子级无 tag 联合原语：`TokenKindMask` + `NeedValueOneOf`（不引入
  `DecodeAny`）」。
- 实现分支：`feat/leaf-tagless-union`（从 `dev/v0.2.0` 的 `9e52e2f`）。
- 下游验证：`mptp_wire` 的 `U16OrStr` 头键改用它（另仓 issue/PR，denco 侧不
  依赖下游）。

## 为什么

`mptp_wire` 的头键 `U16OrStr` 线上要么是 MP 整数（`u16`）要么是 MP 字符串，
**不写变体 tag**：u16 常用值在 MP 里只占 1 字节，加 tag 接近翻倍。既有做法是
在下游格式适配层「读首字节 + 分支 + 预喂」，逻辑私有且无法被 parser/derive
复用；而 `DecodeAction::NeedValue` 只接受单个 `TokenKind`。

否决 `DecodeAny` 的原因：把「能接受什么」藏进运行期，parser 无法在 schema 层
穷尽分派。改用有限 bitmask 后，候选集在类型上显式列出，parser 仍按 concrete
`kind` 分派到具体变体。

## 稳定结论

1. **bitmask 只覆盖 `TokenKind`**：17 个变体占 bit 0..=16，`u32` 足够；
   bit 17..=31 保留。bit 常量显式赋值（不用 enum discriminant），新增 kind 只
   追加 bit、不改旧 bit；`from_kind` 用穷尽 `match` 强制补位
   （`abs_denco/src/message/primitives_.rs`）。
2. **additive 动作**：保留 `NeedValue { kind }`，新增
   `DecodeAction::NeedValueOneOf { kinds }` 与 `ElemKind::ValueOneOf(mask)`。
   公共枚举新增变体对穷尽 `match` 是 breaking（0.x 接受），既有 wire 字节与
   derive 生成物不变。
3. **分类器只 peek**：MP 在 `mp_denco/src/message/one_of_.rs` 把首 tag 映射到
   wire 兼容的 kind 列表（正整数 / `uint8..64` → 整数 kind；`int8..64` / 负
   fixint → 有符号 kind；`f32`/`f64`；`bool`；`str` → `String|Char`；
   `bin` → `Bytes|U128|I128`；`nil` → `Unit`），JSON 在
   `json_denco/src/message/one_of_.rs` 用首字符（`"`、数字/`-`、`t`/`f`、`n`、
   `[`）。两者都与 mask 求交，命中恰好一个才启动既有
   `LeafDecoder`；零个或多个候选一律 `UnexpectedToken`（不做隐式 canonical
   选择）。分类不消费字节，`LeafDecoder` 从 tag 字节开始读，因此 1 字节窗口
   不需要预喂首字节，也没有缓冲/回溯。
4. **wire-disjoint 是 v1 契约**：`U16 | String` 是基线。`U16|U32`、
   `String|Char`、bin 与 `U128/I128`、JSON 数字 kind 之间的联合都属于 wire
   重叠，v1 报错；canonical 选择留待后续 issue。数值范围与语法错误仍由既有
   leaf codec 报（如 JSON `1.5` 在 `U16|String` 下由数字 codec 报
   `InvalidSyntax`）。
5. **null / Option**：`Unit` 位表示接受显式 null（MP `nil`、JSON `null`），
   事件为 `Value { kind: Unit, value: Null }`；`NeedValueOneOf` 不读取
   `OptionRepr`。元素位置的 `allow_null` 也发 `Value { kind: Unit, Null }`
   （nil 的 concrete kind，不选候选）。复合变体（struct/vec/map）的无 tag enum
   仍不支持：lookahead 不可判定，继续留在格式/适配层。
6. **spike 结论**：分类表 256 个 MP 首字节全覆盖，整数 tag 与文本 tag 的候选
   严格不相交；`U16OrStr` 在 1 字节窗口下逐字节解码通过（spike 代码已删除，
   过程保留在 git 历史）。

## 不在范围内（#10 §7）

- 复合变体（struct/vec/map）的无 tag enum、`DecodeAction` / `TokenEvent` 全量
  bitmask、`DecodeAny`；
- 重叠候选的自动 canonical 选择；
- derive 的 `one_of` 语法（本 issue 只做手写 parser 可用的原语）；
- 下游 `mptp_wire` 改造（另仓）。

## 验证

- `mp_denco/tests/message_one_of_.rs`、`json_denco/tests/message_one_of_.rs`：
  `U16OrStr` 整段 + 1 字节窗口、`Vec<U16OrStr>`、非候选 kind 与重叠 mask、
  `Unit`/`allow_null`、既有 `NeedValue` 路径不变。
- `TokenKindMask` 的 17 bit / `from_kind` 穷尽 / `ALL` / `contains`/`union`
  单测在 `abs_denco/src/message/primitives_.rs`。
- 全量：`cargo test --workspace`、`--all-features`、`clippy -D warnings`、
  `cargo doc`、`format_use_imports.py --check`（见 PR 验证记录）。
