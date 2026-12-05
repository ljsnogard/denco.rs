# 下一个工作会话提示词：parser / generator 类型子集可行性

## 0. 仓库与基线

仓库：`/root/projects/me.noli/old-cantare/denco`
分支：`feat/packer-reformer`
基线：包含 `probes/` 历史存档的 HEAD（先 `git log --oneline -5` 确认；不要回滚
用户改动）。先执行 `git status`。

## 1. 必读

- `dev-notes/2026-12-04-v0.2-design.md`：当前设计源。重点 §1（具体代码设计）、
  §2.1（两套原语如何识别/状态流）、§2.7（enum、序列容器、mixed TagWidth）、
  §3（原语缺陷）、§4（扩展路线）。
- `dev-notes/2026-12-04-derive-sans-io.md` §3.2/§3.3：parser/generator 的生成
  算法与槽位/ack 规则。
- `probes/nested_probe/`、`probes/enum_probe/`、`probes/findings/`：已验证的
  wire、嵌套容器、宽度携带、Field Tag 复用与 1 字节 sync/async。
- `mp_denco/tests/two_layer_enum_.rs`、`mp_denco/tests/two_layer_map_.rs`、
  `json_denco/tests/two_layer_.rs`：已有正式测试形状。
- `probes/README.md`：历史存档约定；`probes/` 是临时目录，探索结束后删除。

## 2. 本会话目标

验证**复合层 parser / generator** 在当前要支持的类型子集上的可行性：

```text
u64 | str | [u8] | Vec<T>（T = u64 | str | [u8]） | enum
```

- enum 覆盖 unit / newtype / tuple / struct variant；
- struct 字段、enum payload、struct variant 字段都可以是上述类型；
- 支持嵌套：struct 字段是 enum、struct variant 的 payload 是嵌套 struct、
  enum payload 是另一个 enum；
- Field Tag（字段 tag 与 variant tag）沿用 FNV/rehash，宽度按类型；
- 1 字节同步/异步；同一产品机类型。

**本会话不写 derive 宏**；重点是 parser/generator 的状态机、组合方式和
action/ack 协议。宏生成是之后的阶段。

## 3. 已定方案（不要重新讨论）

- MP enum wire：`[variant_tag, payload]`；unit = `[tag, nil]`；固定宽度 tag；
- variant tag 与字段 tag 共用 FNV/rehash，作用域独立；`TAG_WIDTH` 类型级；
- 原语：`SeqBegin/SeqEnd`、`VariantTag`、`NeedVariantTag`、`FieldBegin/End`，
  与 `StructBegin/End` 分开；
- 动作显式携带 `key_width` / `tag_width`；
- token 层用容器栈（Seq/Struct、count、entries、key_width）；parser 是类型
  专属子状态/栈；
- 错误：token/key/count 错误 rebase，schema 语义错误带绝对偏移；
- 1 字节窗口 + sync/async 共用产品机是验收基线。

## 4. 要验证的核心问题

1. **组合方式**：一个类型图包含 struct、enum、Vec、嵌套 struct/enum 时，
   parser/generator 用「每类型一个状态机 + 子机栈」还是「每类型生成一个扁平
   state enum + 栈」？两种方式对 action/ack 和错误偏移的影响。
2. **generator 不能再用预生成动作计划**：`probes/nested_probe` 用
   `Vec<EncodeAction>` 验证了协议；本会话必须写真正的 cursor/栈状态机，
   按 ack 推进嵌套 payload、字段级容器和 enum payload。
3. **parser 子机**：嵌套 enum/struct 时，父 parser 如何把 `TokenEvent` 路由给
   子 parser？子机完成时如何把值交回父槽位？Vec<T> 的元素如何收齐？
4. **字段级嵌套容器**：`WriteFieldBegin` → 嵌套 struct/seq → `WriteFieldEnd`
   的 ack 顺序；解码侧 FieldKey 后直接进入嵌套容器。
5. **mixed TagWidth**：Outer（u16）包含 enum（u32）时，宽度随动作/帧传递；
   错误宽度必须在 tag marker 处报错。
6. **1 字节 + 异步**：同一个 parser/generator 产品机，同步 `BufReader(1)` 与
   `abs_buff` 1 字节 demand 输出一致。
7. **公共 trait 形状**（只讨论，不擅自改公共 API）：
   `TrMessageDecoder` / `TrMessageEncoder` 的最终名字、关联 `Output` /
   `TAG_WIDTH`、`finish` / `try_into_output`、是否放到 `abs_denco`。
   测试本地可以先用候选名。

## 5. 建议的最小类型图

```rust
struct Envelope {
    id: u64,
    title: String<Global>,
    payload: Vec<u8>,
    tags: Vec<String<Global>>,
    blobs: Vec<Vec<u8>>,
    kind: Kind,
}

enum Kind {
    Unit,
    Num(u64),
    Text(String<Global>),
    Pair(u64, String<Global>),
    Record { id: u64, name: String<Global>, flags: Vec<u8> },
    Nested { inner: Inner },
    Deep(InnerKind),
}

struct Inner { code: u64, label: String<Global> }

enum InnerKind { A, B(u64) }
```

- `Envelope` 的 TagWidth 建议 u16；`Kind` / `Inner` / `InnerKind` 建议 u32；
- `Record` 测试 struct variant 的字段级 Vec；
- `Nested` 测试 struct-in-struct；
- `Deep` 测试 enum-in-enum（有限嵌套，不用 Box）；
- `tags` / `blobs` 测试字段级 Vec<str> / Vec<[u8]>；
- 所有 basic 类型都出现。

## 6. 分阶段工作（每步一个小提交）

### 阶段 P1：struct + Vec 的 parser/generator 骨架

- 先只做 `Envelope`（暂不含 enum 字段）或一个更小的 struct；
- 手写 parser/generator，真实 cursor/状态机，不预生成动作计划；
- 1 字节 sync/async 往返；字段级 Vec。

### 阶段 P2：enum（unit/newtype/tuple/struct variant）

- 加 `Kind` 的 unit/newtype/tuple/struct variant；
- `[variant_tag, payload]`；variant tag 与字段 tag；
- struct variant 的字段级 Vec；1 字节 sync/async。

### 阶段 P3：嵌套 enum/struct 与 mixed TagWidth

- `Kind::Nested { inner: Inner }`、`Kind::Deep(InnerKind)`；
- Outer u16 / Kind u32 / Inner u32；
- parser 子机/栈与 generator 嵌套 ack；
- 宽度不匹配错误。

### 阶段 P4：收敛

- 把可复用的 parser/generator 组合方式、action/ack 序列、错误偏移写成
  findings；更新 `v0.2-design` 的 §2.7/§3/§4（按需求→决策→原则）。
- 可提交的正式测试放 `tests/`；探索代码先放 `.tmp/derive_probe/`，验证后把
  有保留价值的部分复制到 `probes/<name>/` 并提交。

## 7. 验证与验收

- 1 字节同步 + 真实异步：同一产品机类型，字节/输出完全一致。
- 所有 variant/字段组合往返；空 Vec；字段级 Vec；struct variant。
- parser 不持有字节/window；generator 不预生成全部动作；token 层不持有用户
  schema。
- 无字段类型 → 子 codec 的 GAT 投影；无 ctx 闭集 where 子句。
- 错误偏移：未知 variant/字段、宽度不匹配、count 错误。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets`、
  `python3 ../format_use_imports.py --check ...`、单文件 `rustfmt --check`。
- 测试用中英双语文档注释；单元测试/探测命令设置超时。

## 8. 不在本轮

- derive 宏生成（阶段 D 之后）；
- allocator/arena/borrow、`String<&A>` / `Vec<T, &A>`；
- 通用 map/seq（除 `Vec<T>`）、set、Box/Rc/Arc/Cow；
- i64/f64/bool/char/unit 之外的标量；
- JSON enum（variant 名字符串 key）——先做 MP；
- serde adapter、flatten/untagged/borrow；
- 递归类型/Box、trait object。

## 9. 约束

- 公共 trait/API 变更先讨论；一次提交不要过大。
- 私有函数/字段以 `_` 结尾；`mod.rs` 只导出、不写逻辑、不用 `*`。
- 探针：`.tmp/derive_probe/` 先迭代；有保留价值的复制到 `probes/` 并提交；
  `probes/` 是临时历史存档，探索结束后删除。
- 不要回滚用户改动；不要对全仓库跑 `cargo fmt`。

## 10. 开始前先确认

如果以下细节尚未在会话中确认，先问用户：

- parser/generator 的最终 trait 名字与 crate 落点（`abs_denco` 还是测试本地）；
- generator 用「每类型 cursor 状态机 + 子机栈」还是「生成扁平 state enum + 栈」；
- enum-in-enum / struct-in-struct 是否必须在本会话完成，还是先做 struct+enum+Vec；
- JSON enum 是否在本会话范围（默认不做）。

## 11. 交付物

1. `.tmp/derive_probe/` 或 `probes/` 的 parser/generator 可行性代码（不要求宏）。
2. 1 字节 sync/async、嵌套 enum/struct、字段级 Vec、mixed TagWidth 的测试。
3. `v0.2-design` 的结论增量：需求 → 技术决策 → 抽象原则；不要写工作报告。
4. 最终回复：parser/generator 组合方式、action/ack 序列、未决问题、验证结果。
