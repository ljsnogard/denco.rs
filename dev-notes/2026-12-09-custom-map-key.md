# 自定义 map key：`ElemKind` + `TrMapKey`（定稿于 #22）

一句话结论：自由 map 的 key 位置用 `ElemKind` 表达形状，允许「内置叶子」与
「叶子形状用户类型」；用户 key 由 `abs_denco::message::TrMapKey`（`TrDecode`
的扩展，声明候选 kind 集合与编码投影）描述。MessagePack 无损往返；JSON 对象
key 恒为字符串，无 tag 联合在两侧都报 `UnsupportedMapKey`。

- issue：[#22](https://github.com/ljsnogard/denco.rs/issues/22)。
- 实现：PR [#24](https://github.com/ljsnogard/denco.rs/pull/24)（`dev/v0.2.0`）。
- 下游触发源：`mptp_wire::Headers<A>`（`HeaderKey<A> = U16OrStr<AllocString<A>>`，
  线上 `uint16 | str` 无 tag 联合）。其 `HeaderVal::Obj` 的独立阻塞见
  [#23](https://github.com/ljsnogard/denco.rs/issues/23)，不在本项范围。

## 为什么

旧实现有四层叠加限制，只放开任一层都不够：

1. `schema_.rs` 的 map 分支先 `leaf_kind_` 归成 `LeafKind`，白名单只有 String 与
   整数标量；
2. `Wire::Map.key` 固定为 `Wire::Leaf` 节点；
3. map 子机的 key 落槽用单 kind 的叶子槽构造；
4. 公开动作 `NeedEntryOrEnd { key: TokenKind }` / `WriteEntryBegin { kind, value }`
   只表达「key 是一个 leaf token」。

而 `u16 | str` 这种无 tag 联合需要 token 层接受**候选集合**（与 #10 的
`NeedValueOneOf` 同构）；key 类型又是不透明用户类型 / 类型别名，derive 无法展开
它的 wire，形状必须由类型自己声明。

## 稳定结论

1. **解码动作**：`DecodeAction::NeedEntryOrEnd { key: ElemKind }`。token 层在 key
   位置只接受 `ElemKind::Value`（String / 整数）与 `ElemKind::ValueOneOf`
   （无 tag 联合，候选同样只允许 String / 整数）；容器形状报格式错误。MP 复用
   one-of 的「首 tag peek + 整数族宽探测 + 按声明顺序值域收敛」路径。
2. **编码动作**：新增 `EncodeAction::WriteEntryBeginOneOf { keys, kind, value }`，
   与 `WriteEntryBegin` 共用 `EncodeAck::EntryBegin`；`keys` 让 token 层看见
   「这是联合 key」。MP 校验 `kind ∈ keys` 后按叶子写出；JSON 直接报
   `UnsupportedMapKey`。
3. **key 契约**：`pub trait TrMapKey: TrDecode { const KINDS: TokenKindMask;
   fn key_ref(&self) -> (TokenKind, ValueRef<'_>); }`。解码仍用 `TrDecode` 子机
   构造 key（手写 codec 的类型也可作为 key）；`KINDS` 与 `key_ref` 供动作与编码
   使用。derive 为「无 tag 且全部 variant 是 String / 整数叶子」的 enum 自动
   实现；其它形状不实现，从而在 map key 位置得到编译错误。
   - `TrMapKey` 由 `#[derive(Decode)]` 生成（它依赖 `TrDecode`）；只 derive
     `Encode` 的 key 类型不能用于 map key。
4. **JSON 语义**：对象 key 恒为字符串，`"42"` 无法区分整数 `42` 与字符串 `"42"`，
   该形状不可逆。JSON 的解码与编码都报 `UnsupportedMapKey`；MP 无此问题。
5. **untagged enum 的 `TrDecode`**：untagged 分支此前绕过了公共的 `TrDecode`
   impl（#14 要求每个派生类型都有），`TrMapKey` 需要它，本项一并补齐。
   副作用：手写 `TrDecode` 与 derive untagged 同时存在会 impl 冲突（0.x 接受）。
6. **内置 key 不变**：String / 整数标量的 wire 字节与语义保持原样；`Node` 的
   map 分类 helper 改为携带 key 节点而不是 key `LeafKind`，map key 不再参与父机
   的「用户子机配对」（`contains_paired_user_`）。

## 验证

- `crates/denco_macro/tests/map_key_.rs`：MP 往返（`BTreeMap` / `HashMap` /
  allocator key）、JSON 两侧 `UnsupportedMapKey`、内置 key 回归；
- `cargo test --workspace`、`cargo test -p denco_macro --features type-id`、
  `cargo clippy --workspace --all-targets -- -D warnings`；
- 既有 `NeedEntryOrEnd` 手写 parser 全部改为 `ElemKind::Value(..)`。
