# 下一会话：denco_macro 支持自定义 map key（mptp_wire Headers<A>）

> 交接提示词，不是设计定稿。先读历史、复现、定位约束来源，再与用户讨论方案；
> 不要预设实现方式。

## 任务

`mptp_wire::Headers<A>` 的 `map_` 字段是
`BTreeMap<HeaderKey<A>, HeaderVal<A>, A>`，其中
`HeaderKey<A> = U16OrStr<AllocString<A>>`（`u16 | str` 的无 tag 联合）。
当前 `#[derive(Decode, Encode)]` 报：

```text
denco derive 的 map key 只支持 String 与整数标量
```

目标是解除这个限制：让 `Headers<A>` 或一个最小的「自定义 key 类型」能够 derive，
并补测试防回归。**本任务只聚焦 map key**；`Headers` 可能还有独立的派生阻塞（见下），
是否连带处理由下一会话与用户确认。

## 复现

环境：`mptp_rpc` 的 workspace 已通过 `Cargo.toml` 的 `[patch]` 指向同级
`../denco`；工具链为 nightly。`mptp_wire` 是 `no_std + alloc` 风格（`lib.rs` 有
`#![feature(allocator_ext)]`），但用的是 std 的 `BTreeMap` 等类型。

```sh
cd old-cantare/mptp_rpc
cargo check -p mptp_wire
```

当前预期错误：

1. `mptp_wire/src/headers_.rs:401`（`Headers.map_`）：
   `denco derive 的 map key 只支持 String 与整数标量`
2. `mptp_wire/src/headers_.rs:71`（`HeaderVal::Obj`）：
   `denco derive 的泛型用户类型实参必须是本类型声明的 allocator 类型参数`
   （`ObjEnvelope<Box<[u8], A>>` 的独立问题；不要和 map key 混为一谈）
3. 上述两个 derive 失败后会带出一批 `E0283` 级联错误，可忽略，先看前两条。

先检查 `mptp_rpc` 的 `git status`：`mptp_wire/src/headers_.rs`、`num_or_str_.rs`
等有**用户未提交的 WIP**，不要覆盖或回退。

## 历史从哪里找

- denco 仓库：`dev/v0.2.0`，当前应至少包含 PR #21 的 merge commit
  `f96626488110a43ed89cdb3e9d9eab6919ca67a0` 与后续 dev-notes 提交。
- [`dev-notes/README.md`](README.md) 的 issue 索引，重点看 **#20**。
- GitHub **issue #20** 与其评论、**PR #21**：
  - #20/PR #21 只覆盖 `BTreeMap`/`BTreeSet`/`HashMap`/`HashSet` 的 allocator
    与 hasher、以及 `AllocatorClone` 识别；
  - 当时明确把「自定义 map key」列为 **Headers 的其它阻塞、未纳入 #20**；
  - 用户本轮明确**不为 map key 开新 issue**，所以不要去找一个不存在的 key issue；
    历史线索在 #20 评论/PR #21 的边界说明和 `mptp_wire` 的 WIP 改动里。
- 实际触发源：
  - `mptp_wire/src/headers_.rs` 的 `Headers<A>`、`HeaderVal<A>`；
  - `mptp_wire/src/num_or_str_.rs` 的 `U16OrStr<S>`（头键的 `u16 | str` 表示，
    线上不写 variant tag；该类型当前没有 `Encode`/`Decode` derive）；
  - `mptp_wire/src/mp_frame_.rs` / `wire_.rs` 中头键的手写 MP 读写逻辑，可作为
    现有 wire 语义的参考，不要先假设要改它。

## 供参考的 denco_macro 代码位置

以下行号基于 `dev/v0.2.0` 的当前实现，后续提交可能移动；用搜索定位。

1. **schema 层的直接限制**
   - `denco_macro/src/schema_.rs` 的 map 分析分支（约 1990 行）：
     ```rust
     let Some(key) = leaf_kind_(key_ty) else {
         return Err(Error::new_spanned(
             key_ty,
             "denco derive 的 map key 只支持 String 与整数标量",
         ));
     };
     if !is_map_key_kind_(key) { /* 同一条错误 */ }
     ```
   - `is_map_key_kind_`（约 617 行）：白名单只有 `String` 与整数（`U8..U128` /
     `I8..I128`）。
   - `leaf_kind_`（约 1546 行）：只把标量 / `String` 路径识别成 `LeafKind`；
     其它类型返回 `None`，因此自定义 key 在第一步就被拒绝。
2. **wire 树**
   - `denco_macro/src/wire_.rs` 的 `map_key_node_`（约 256 行）：
     `Wire::Map { key: Box<Node>, ... }`，key 节点固定为
     `Wire::Leaf(kind)` 形态；`Wire::Map` / `Node` 的注释也写明 key 是 leaf。
3. **解码 map 子机**
   - `denco_macro/src/dec_machine_.rs` 的 `emit_dec_map_machine_`（约 1289 行）：
     `let key_kind = match &key.wire_ { Wire::Leaf(kind) => *kind, _ => ... }`；
     `Source` 里 `NeedEntryOrEnd { key: #key_tokens }` 只带一个
     `TokenKind`；key 事件按单一 kind 落槽。
4. **编码 map 子机**
   - `denco_macro/src/enc_machine_.rs` 的 `emit_enc_map_machine_`（约 1200 行）：
     key 同样要求 `Wire::Leaf`；`leaf_payload_from_ref_` /
     `WriteEntryBegin { kind, value }` 只表达单一 leaf key。
5. **动作协议（真正的结构性约束）**
   - `abs_denco/src/message/primitives_.rs`：
     - `DecodeAction::NeedEntryOrEnd { key: TokenKind }`（约 636 行）；
     - `EncodeAction::WriteEntryBegin { kind: TokenKind, value: ValueRef }`
       （约 803 行）；
     - `TokenKind`（约 73 行）。
   - 这说明限制不仅在宏的校验；整个 map 状态机的「key 是一个 leaf token」
     假设也在这里。任何方案都要先判断是否需要改动公开动作枚举 / token 契约；
     按项目规则，公开 API 变更需先与用户/团队讨论。
6. **对照实现**
   - `mptp_wire/src/num_or_str_.rs`：`U16OrStr` 的语义、`TrNumOrStr` 实现、
     以及 `mp_frame_`/`wire_` 中手写的「按首 tag 区分 int / str」逻辑；
   - `mptp_wire/src/headers_.rs` 的 `HeaderKey` 别名与 `Headers<A>` 字段。

## 需要先确认的问题（不要直接实现）

- 自定义 key 在 wire 上允许什么形状？`U16OrStr` 这种「无 tag 的 u16 | str 二选一」
  与现有 `TokenKind` 单值动作如何对齐？
- 是否只支持「key 是用户类型且其 wire 可收敛到 String/int」？还是允许更一般的
  子机 key？
- 宏侧需要什么用户声明（自动推导 / 显式标注 / 新 trait / 关联项）？会不会改动
  公开 API？
- 现有 String / 整数 key 的 wire 必须保持不变；`HashMap`/`BTreeMap` 的 key 语义
  与 allocator 已支持面不能被破坏。

## 验收（暂定）

- `mptp_wire` 的 map key 错误消失（`Headers<A>` 或一个最小自定义 key 类型）；
- 现有 map key 测试与全部 `denco_macro` 测试不回归；
- 新增至少一个「自定义 key 类型」的 derive + 往返测试；
- 若 `HeaderVal` 的独立错误仍阻止 `Headers` 验证，记录并询问用户是否连带处理；
- 公开 API 变更先讨论，不直接定稿。

## 备注

- 本任务不做 `mptp_rpc` 的提交，除非用户明确要求；先保留其 WIP。
- 测试使用 nightly；`BTreeMap`/`BTreeSet` 的显式 allocator 需要
  `allocator_ext` / `btreemap_alloc`，`HashSet`/`HashMap` 的 allocator 需要
  `allocator_ext`，且生成物使用用户 crate 的 `::std`。
- 别把 `AllocatorClone`（已在 #20 修复）误当成当前问题；当前问题是 **map key
  的自定义类型**。
