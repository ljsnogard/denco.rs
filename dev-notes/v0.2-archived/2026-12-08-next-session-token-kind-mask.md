> **2026-12-08 完成**：spike（MP/JSON 首 tag/首字符分类 + 1 字节窗口）与
> `TokenKindMask` / `NeedValueOneOf` / `ElemKind::ValueOneOf` 实现、测试均已完成；
> 结论摘要见 [`2026-12-08-token-kind-mask.md`](../2026-12-08-token-kind-mask.md)，本提示词仅作历史。

# 下一个会话的提示词：叶子级无 tag 联合（`TokenKindMask`）

## 0. 任务与分支

- 仓库：`denco`；当前分支 `dev/v0.2.0`（`260489f`，type-id PR #9 已合并）。
- 必读 issue：[#10](https://github.com/ljsnogard/denco.rs/issues/10)
  「叶子级无 tag 联合原语：`TokenKindMask` + `NeedValueOneOf`（不引入
  `DecodeAny`）」。
- 从 `dev/v0.2.0` 新建 `feat/token-kind-mask`；不要动 `main`。
- 范围：`abs_denco` + `mp_denco` + `json_denco` + 测试/文档。
  `mptp_wire` 是下游验证，另仓处理；先在 denco 侧跑通。

## 1. 开始前必做

1. `git status`、`git branch --show-current`。工作区不干净先停下问用户。
2. 完整读 issue #10，**不要重新讨论边界**：
   - 只做**叶子 `TokenKind`** 的 mask；不碰 `TokenEvent` / `DecodeAction` 全量；
   - 不支持 struct/vec/map 的无 tag enum（wire 不可 lookahead 判定）；
   - 不引入 `DecodeAny`；
   - v1 只支持 **wire-disjoint** 候选集（`U16OrStr` 是基线）。
3. 读代码（不要凭印象）：
   - `abs_denco/src/message/primitives_.rs`（`TokenKind` / `DecodeAction` /
     `ElemKind` / `elem_kind` / `or_null`）；
   - `mp_denco/src/message/decode_.rs`、`mp_denco/src/message/leaf_.rs`
     （`NeedValue`、`start_leaf_`、`LeafDecoder`）；
   - `json_denco/src/message/decode_.rs`、`json_denco/src/message/leaf_.rs`；
   - `mptp_rpc/mptp_wire/src/{mp_frame_,wire_,num_or_str_}.rs`（`U16OrStr` 的
     现有首字节分派）；
   - `dev-notes/2026-12-04-v0.2-design.md` 中「untagged 归格式/适配层」段落。

## 2. 先做 spike（时间盒，不改公共 API）

目标：证明 MP 的 `U16OrStr` 能在 **1 字节窗口** 下无 tag 解码，再决定 API 细节。

- 在 `.tmp/token-kind-mask/spike/` 或临时分支做，不先改 `abs_denco::message`
  的公开面。
- 必须回答：
  1. MP 首 tag → 候选 `TokenKind` 的分类表：positive fixint / uint8..64 /
     int8..64 / negative fixint / f32 / f64 / bool / fixstr / str8..32 /
     bin8..32 / nil，分别落到哪些 kind；`U16|STRING` 是否严格不相交。
  2. 分类器能否只 peek、不消费，并复用 `LeafDecoder::new_for_(kind)`；
     1 字节窗口下是否需要预喂首字节。
  3. 序列元素 `Vec<U16OrStr>` 的路径：`ElemKind::ValueOneOf` 是否足够；
     `allow_null` / `Option` 是否需要额外动作。
  4. JSON 的首字符分类（`"` / 数字 / `t`/`f` / `n`）与数字 kind 的重叠边界。
- 产出 `.tmp/token-kind-mask/SPIKE.md`：分类表、代码位置、结论、风险。
- 如果发现候选集不可判定、需要回溯/缓冲，或 `Option` 语义无法收敛：
  **停下来更新 issue #10**，不要直接改公共 API。

## 3. 实现（spike 通过后）

按 issue #10 §4 落地：

- `abs_denco`：`TokenKindMask`（17 bit、u32、显式常量、`from_kind` 穷尽、
  `ALL`、`contains`/`union`）；`DecodeAction::NeedValueOneOf`；
  `ElemKind::ValueOneOf`；保留 `NeedValue` / `Value`。
- `mp_denco` / `json_denco`：peek → 分类 → mask 校验 → 启动既有 leaf 解码器；
  序列元素与错误路径同步。
- 测试：
  - mask 的 17 个 bit、`from_kind` 穷尽、`ALL`、`contains`/`union`；
  - `U16OrStr` 形状的 MP/JSON 解码；1 字节窗口；
  - 非候选 kind 报错；`Vec<U16OrStr>`；
  - 既有 `NeedValue` 路径和 derive 生成物字节不变。
- 测试注释按 `old-cantare/AGENTS.md` §2 中英双语；单元测试超时 <1 分钟，
  全量 <5 分钟。
- 下游 `mptp_wire`：denco 测试全绿后，把 `U16OrStr` parser 改为
  `NeedValueOneOf`；value 的 `uint16 | [type_id, bin]` 仍留在适配层。
  另仓开 issue/PR，必要时用 `[patch]` 指向本地 denco。

## 4. 验证

```text
cargo test --workspace
cargo test --workspace --all-features
cargo test -p mp_denco
cargo test -p json_denco
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo doc --workspace --all-features --no-deps
python3 ../format_use_imports.py --check abs_denco mp_denco json_denco
```

另外必须有一个 **1 字节窗口** 的 `U16OrStr` 测试（MP 与 JSON 各一）。

## 5. 提交与 PR

- 小步提交：mask 原语 → MP → JSON → 测试/文档；每笔说明「为什么 + 验证」。
- PR 目标 `dev/v0.2.0`，正文用 dsh badge，写 `Closes #10`；
  按最近流程，未准备好前不要推送。
- 完成后回填 `dev-notes/README.md` 的 issue 索引与稳定结论摘要。

## 6. 不要做

- 不要把 `TokenEvent` / `DecodeAction` 全量塞进一个 bitmask；
- 不要支持 struct/vec/map 的无 tag enum；
- 不要引入 `DecodeAny`；
- 不要为重叠候选（`U16|U32`、`String|Char`、JSON Bytes 与数组）做隐式
  canonical 选择；v1 只允许 wire-disjoint；
- 不要改变现有 wire 字节或 derive 生成物；
- 不要用 enum discriminant 当 bit；显式常量，新增 kind 只追加 bit。
