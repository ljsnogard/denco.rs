# 叶子级无 tag 联合：`TokenKindMask` + `NeedValueOneOf`（定稿于 #10）

一句话结论：叶子值的「多选一」用显式 `TokenKindMask` 表达；token 层按格式的 wire
族把候选收敛到唯一 concrete kind 后复用既有 leaf codec。整数族允许重叠：先按族内
最宽 codec 解码一次，再按 `TokenKind` 声明顺序取首个能表示该值的候选（`u16|u32`
的 300 → `U16`、70000 → `U32`）；非整数族仍要求 wire-disjoint。不引入
`DecodeAny`、不回溯、不缓冲整值。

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

## 调研：serde untagged 怎么支持重叠候选

- serde 文档明确 untagged「按声明顺序逐个尝试 variant，第一个反序列化成功的
  生效」，且需要 `alloc`；实现上先 `ContentVisitor` 把**整个值缓冲**成
  `Content`，再用 `ContentRefDeserializer` 逐个 variant 重试
  （[enum representations](https://serde.rs/enum-representations.html)、
  `serde_derive/src/de/enum_untagged.rs`、`serde/src/private/de.rs`）。
- `Content` 会保留数字的 wire 宽度（`visit_u16` → `Content::U16`），但
  `deserialize_integer` 只是把 `Content::U32` 转给 `visit_u32`；`u16` 的 visitor
  对 `visit_u32` / `visit_u64` 做范围检查后接受。因此 **宽度标记不约束类型**，
  untagged 的取舍由「variant 顺序 + 值域」决定，而不是 u16/u32 标头。
- rmp-serde 同样：`deserialize_u16` 读任意整数 marker 后交给 `any_num` →
  `visit_u32` / `visit_u64`，由 serde 的 visitor 做范围检查；uint32 tag 携带的
  300 完全可以解码成 `u16`。
- MessagePack 的宽度是**编码形状**而非类型：u32 的 300 在 denco 的编码器里也是
  `uint16`（`U64Encoder` 最小表示），u32 的 5 与 u16 的 5 都是同一个 positive
  fixint。所以「u16 和 u32 标头就能区分类型」只在值超出较窄类型时成立；同值
  区间内的 wire 完全一致，任何解码器都只能按值域/声明顺序做 canonical 收敛。

denco 的落地不需要 serde 的整值缓冲：整数 token 的值域在解码时已经精确，且族内
最宽 codec（MP `u64`/`i64`、JSON `u128`/`i128`）一次就能解出。于是把「缓冲 +
逐 variant 重试」替换成「一次宽解码 + 按声明顺序的值域 first-fit」：

- MP：无符号 tag（positive fixint / `uint8..64`）用 `u64` 探测，有符号 tag
  （negative fixint / `int8..64`）用 `i64` 探测；探测结果按 `U8,U16,...,I8...`
  顺序取首个能表示该值的候选。有符号 tag 只看有符号候选（与 `NeedValue` 的
  codec 接受面一致）。
- JSON：数字没有宽度标记，但整数值精确；非负数字用 `u128`、负号开头用 `i128`
  探测，再按同一顺序收敛（`-0` 按 0 处理）。
- 语义等价于「先声明窄、再声明宽」的 serde untagged；denco 用固定的
  `TokenKind` 声明顺序代替用户 variant 顺序，因此不需要 `Content` 缓冲，也不
  需要回溯。

## 稳定结论

1. **bitmask 只覆盖 `TokenKind`**：17 个变体占 bit 0..=16，`u32` 足够；
   bit 17..=31 保留。bit 常量显式赋值（不用 enum discriminant），新增 kind 只
   追加 bit、不改旧 bit；`from_kind` 用穷尽 `match` 强制补位
   （`crates/abs_denco/src/message/primitives_.rs`）。
2. **additive 动作**：保留 `NeedValue { kind }`，新增
   `DecodeAction::NeedValueOneOf { kinds }` 与 `ElemKind::ValueOneOf(mask)`。
   公共枚举新增变体对穷尽 `match` 是 breaking（0.x 接受），既有 wire 字节与
   derive 生成物不变。
3. **整数族按值收敛**：MP 首 tag 编码宽度与符号，JSON 数字值精确；
   同一数值可能被多个整数 kind 表示时，先解码一次再按声明顺序 first-fit。
   `U16|U32` 由此可用（300 → `U16`、70000 → `U32`）；非规范宽度（uint32 tag
   携带 300）仍按值收敛到 `U16`，保证与 serde 的「范围优先」一致。
4. **非整数族仍要求 wire-disjoint**：`String|Char`（str 没有长度/类型标记）、
   `Bytes|U128|I128`（16 字节 bin 同时是 U128/I128 的表示）、多个浮点 kind
   （JSON 文本无宽度；MP 的 f32/f64 tag 已天然区分）都不做隐式 canonical 选择，
   命中多个候选时报 `UnexpectedToken`；canonical 选择留给后续的 ordered
   candidates 设计。
5. **分类只 peek**：MP 首 tag / JSON 首个非空白字符决定 wire 族与是否进入宽探测；
   探测 codec 从 tag 字节开始读，1 字节窗口不需要预喂首字节；收敛只做值域检查，
   不消费额外字节、不缓冲、不回溯。
6. **null / Option**：`Unit` 位表示接受显式 null（MP `nil`、JSON `null`），
   事件为 `Value { kind: Unit, value: Null }`；`NeedValueOneOf` 不读取
   `OptionRepr`。元素位置的 `allow_null` 也发 `Value { kind: Unit, Null }`
   （nil 的 concrete kind，不选候选）。复合变体（struct/vec/map）的无 tag enum
   仍不支持：lookahead 不可判定，继续留在格式/适配层。
7. **spike 结论**：分类表 256 个 MP 首字节全覆盖，整数 tag 与文本 tag 的候选
   严格不相交；`U16OrStr` 在 1 字节窗口下逐字节解码通过（spike 代码已删除，
   过程保留在 git 历史）。

## 不在范围内（#10 §7）

- 复合变体（struct/vec/map）的无 tag enum、`DecodeAction` / `TokenEvent` 全量
  bitmask、`DecodeAny`；
- 非整数族的 canonical 选择与「按用户声明顺序」的 ordered candidates API；
- derive 的自动 untagged 表示（已由 #12 落地，见
  [`2026-12-08-auto-untagged-derive.md`](2026-12-08-auto-untagged-derive.md)）；
- 下游 `mptp_wire` 改造（另仓）。

## 验证

- `crates/mp_denco/tests/message_one_of_.rs`：`U16OrStr` 整段 + 1 字节窗口、
  `Vec<U16OrStr>`、非候选 kind、整数族重叠（`U16|U32`、`I16|I32`、`U16|I32`、
  非规范宽度、无解）、`Vec<U16OrU32>`、`Unit`/`allow_null`、既有 `NeedValue`
  路径不变。
- `crates/json_denco/tests/message_one_of_.rs`：同上；数字带尾部空格作为 token 边界，
  `-0`、整数/浮点混合仍报 `UnexpectedToken`。
- `TokenKindMask` 的 17 bit / `from_kind` 穷尽 / `ALL` / `contains`/`union`
  单测在 `crates/abs_denco/src/message/primitives_.rs`；整数收敛单测在
  `crates/mp_denco/src/message/one_of_.rs` 与 `crates/json_denco/src/message/one_of_.rs`。
- 全量：`cargo test --workspace`、`--all-features`、`clippy -D warnings`、
  `cargo doc`、`format_use_imports.py --check`（见 PR 验证记录）。
