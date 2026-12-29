# 下一会话交接：开始实现 denco v0.3

本轮只完成了设计草稿、布局迁移和探针验证；**v0.3 功能尚未实现**。下一会话直接
在 `dev/v0.3.0` 上按设计开始实现，不要继续扩写概念设计。

## 1. 必读

1. [`dev-notes/2026-12-30-v0.3-codec-adapters.md`](2026-12-30-v0.3-codec-adapters.md)
   —— v0.3 设计草稿（修订版，尚未定稿）；包含能力范围、状态机不变量、分层设计、
   实施顺序和未决项。
2. [`dev-notes/experiments/README.md`](experiments/README.md) 与
   [`dev-notes/experiments/v03-probe/README.md`](experiments/v03-probe/README.md)
   —— 已入库的最小实验及其运行方式。
3. 工作区 `old-cantare/AGENTS.md` 与 [`dev-notes/README.md`](README.md)：测试文档、
   issue-first、提交、allocator/unsafe 等纪律。
4. 当前所有**正式 crate** 位于仓库 `crates/`；实验位于 `dev-notes/experiments/`
   （独立 Cargo workspace，不参与正式构建）。旧 `.tmp/v03-probe` 已删除，不要
   再依赖它。

设计稿第 12 节列有需要 issue 定稿的未决项。旧 issue 不再作为 v0.3 的约束；如果
需要在实现前定稿新的公共 API/设计取舍，新建或更新 v0.3 专用 GitHub issue，并在
issue 中记录决定，不要只留在聊天或 dev-notes 中。

## 2. 目标与硬约束

按设计稿实现全部 v0.3 目标：

- 用 **`TrEncode<T>` / `TrDecode<T>`**（`T = Self` 默认）取代旧 trait；
- 静态字段/容器适配器与协议：`as`、`encode_as`、`decode_as`、`Same`、allocator
  策略、owned 编码输出、字段/payload 自定义 codec 统一走 trait 工厂；
- **`initial_value`** / `#[denco(default)]` 缺省值，对齐 deser；
- 动态层：`Value`、`DecodeAny`、`Recording`、`Extension` 原子、`Layer`；
- 回溯/重试适配器（`PickFirst`、`OneOrMany`、`DefaultOnError`、`VecSkipError`、
  untagged 动态路径等）；
- 校验、路径、限额、错误附件、wire 元数据；
- 新的独立 proc-macro crate：
  - 目录 `crates/denco-derive/`，Cargo 包名 `denco-derive`，导入名 `denco_derive`；
  - 不依赖、不修改 `crates/denco_macro/`；旧 `denco_macro` 保持 v0.2 语义；
  - 属性：`as` 不变，`serialize_as` 改为 `encode_as`，`deserialize_as` 改为
    `decode_as`；
  - probe 里没有实现宏，next session 要真正创建并验证该 crate。

**绝对不能破坏**：目标类型的 derive 仍生成 sans-io 静态状态机（
`TrMessageDecoder` / `TrMessageEncoder`），五种驱动（sync / buffex / tokio / smol /
compio）与运行时无关；动态、Recording、Layer、回溯适配器只能作为额外手写机器/
包裹器/replay，不把 typed 生成物变成运行时 schema 解释器。具体影响表见设计稿 §10。

实现顺序按设计稿 §11；每个小步都要跑：

```text
# 仓库根目录
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline
cargo doc --workspace --no-deps --offline
cargo +stable build --workspace
```

测试还需覆盖 1 字节窗口、至少一个异步驱动、自定义 allocator，并按 AGENTS.md
给所有测试写中英双语文档注释。不要对全仓运行无理由的 `cargo fmt`，不要无理由
增加 `unsafe`。

## 3. 当前已验证的实验

已入库：`dev-notes/experiments/v03-probe`。运行：

```text
cd dev-notes/experiments/v03-probe

# 正向验证：target 参数 trait、叶子/递归容器适配器、
# Global/同 allocator 策略、JSON 1 字节窗口、记录值 replay/重试
cargo run --offline --bin v03-probe
# 预期：`probe: all assertions passed`

# 正例：缩短 next 生命周期能让 generator 自持有临时字符串；
# 但设计上不足以保证格式产品机跨 feed 持有时安全，需结合 owned 编码值
cargo run --offline --bin owned_new_ok

# 负例：现有 TrMessageEncoder 借用契约下，自持有临时字符串预期编译失败；
# 该 bin 只在 feature 下编译，普通构建不会失败
cargo check --offline --features negative-probe --bin owned_old_fail
# 预期：lifetime may not live long enough
```

实验说明见 `dev-notes/experiments/v03-probe/README.md`。不要把探针复制回 `.tmp`；
后续实验继续放入 `dev-notes/experiments/<name>/` 并纳入 git。

## 4. 参考实现：deser

- **本地源码**：`/root/projects/github-oss/deser`
- **上游**：<https://github.com/mitsuhiko/deser>
- 关键入口：
  - [`README.md`](/root/projects/github-oss/deser/README.md)、
    [`SERDE.md`](/root/projects/github-oss/deser/SERDE.md)、
    [`LIMITATIONS.md`](/root/projects/github-oss/deser/LIMITATIONS.md)
  - 适配器核心：`deser-core/src/adapters/mod.rs`、`deser-core/src/adapted.rs`、
    `deser-core/src/adapters/stock.rs`、`deser-core/src/adapters/forms.rs`、
    `deser-core/src/adapters/text.rs`
  - 容器适配器（`Option<A>` / `Vec<A>` 递归）：`deser-core/src/de/impls.rs`、
    `deser-core/src/ser/impls.rs`
  - derive 的属性解析与目标参数化：`deser-derive/src/attr.rs`、
    `deser-derive/src/ser.rs`、`deser-derive/src/de.rs`
  - 校验：`deser-validate/README.md`、`deser-validate/src/check.rs`、
    `deser-validate/src/validated.rs`
  - Layer：`deser-core/src/de/layer.rs`、`deser-core/src/ser/layer.rs`；
    路径/位置：`deser-path/`、`deser-location/`；限额：
    `deser-core/src/de/limits.rs`
  - Recording / 动态值：`deser-core/src/de/recording.rs`、`deser-value/`、
    `deser-transcode/`
  - Extension 原子：`deser-core/src/ext/mod.rs`、`deser-core/src/ext/known.rs`
- deser 仅支持自描述格式，内部是事件 sink/emitter + arena；它是有意的实验库。
  只借鉴其**类型级适配器组合、initial_value、Check、Layer/Recording/Extension
  语义**等设计，不要直接把 denco 改成 deser 的运行时事件总线，也不要引入 deser
  依赖。denco 仍需保留编译期 schema 生成的静态状态机。

## 5. 第一批实现建议（按设计稿 §11）

1. 先把 `crates/abs_denco` 的 `TrEncode` / `TrDecode` 改为目标参数形式，迁移
   内置叶子、`TrMapKey`、现有生成物和 crates/tests 的调用点。
2. 创建独立 `crates/denco-derive`，让它生成新 trait 的自身 impl、`as` /
   `encode_as` / `decode_as`、trait 工厂字段、`initial_value`/缺省生成；
   **不要修改 `crates/denco_macro`**。
3. 旧 `denco_macro` 在新 trait 下如何保留：按设计稿 §12.7 在 issue 定稿。候选是
   冻结为 v0.2 legacy（移出 v0.3 workspace 或单独分支）；当前第一方 v0.3 crates 全部
   改用 `denco-derive`。
4. 再推进适配器、owned 编码输出、`initial_value`、动态协议/Value、Recording/
   replay、回溯适配器、Layer/诊断。动态与回溯能力需要新探针验证后才能定稿具体
   协议形状；按设计稿 §2.2 的待验证清单执行。

## 6. 当前分支检查点

- 分支：`dev/v0.3.0`。
- 已提交：最初设计草稿与按全量能力范围修订的设计草稿（见 `git log`）。
- 当前工作树在本轮交接准备完成后应包含（详见 git status）：
  - 正式 crates 从仓库根迁至 `crates/`；
  - demo 脚本与文档路径已按 `crates/denco_demo/` 更新；
  - `dev-notes/experiments/v03-probe` 入库；
  - 本交接提示词与设计稿路径已更新。
- 正式 crate 的路径依赖均按新布局调整；实验是独立 workspace。

## 7. 依赖基线（2026-12-30 已刷新）

`cancel_rs` 更新后，denco 依赖链中的本地仓库已同步到远端最新（从仓库根看
`../<repo>`）：

- `cancel_rs` main：`d3690aa`（`[abs_cancel]` ChildToken GAT 生命周期与
  `clone_token`）
- `buffex.rs` main：`ee09d5f`（Follow `abs_cancel` update）
- `abs_art` main：`8685d75`（compio mock-clock 修复）
- 未变化且与远端一致：`abs_sync.rs` `2bd5f72`、`abs_async_iter` `88cf05a`、
  `str_util_rs` `bc492d6`、`abs_mm`（dev/0.3.0）`513f85e`、`mm_ptr`
  （dev/0.2.0）`49f8398`；`anylr.rs` 不在 old-cantare 本地检出，锁定/远端
  dev/0.2.0 均为 `1fadebad`。

denco 根 `Cargo.lock` 已用这些新修订重新解析（锁文件被 .gitignore 忽略，
不入库）；验证命令为 `cargo test --workspace --offline`、`cargo +stable build
--workspace --offline`、`cargo check -p denco_demo --features driver --offline`，
均通过。后续 agent 如需查看真正构建用的依赖源码，优先使用这里的本地仓库，
而不是 cargo 缓存中的旧 git checkout。
