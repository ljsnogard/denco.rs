# v0.2 恢复 type-id（结构化类型指纹）

**一句话结论（2026-12-08，定稿于 [#8](https://github.com/ljsnogard/denco.rs/issues/8)）**：
把 v0.1 代码线 `66ac83b` 的 type-id 能力迁回 v0.2。公开 API 名称保持不变；规范输入
升级到 **v2**（新增 `BYTES`，按 v0.2 复合层的 Bytes 语义归一 `Vec<u8>` / `&[u8]` /
`Box<[u8]>` 等）；`#[denco(tag)]` / `#[denco(tag_width)]` **不参与**指纹；三个宽度
各自用原生宽度哈希（默认 FNV-1a 32/64/128，`type-id-murmur3` 切到 Murmur3
x86_32 / MurmurHash64A / x64_128）。

## 背景

- 需求与两轮设计定稿来自 v0.1 代码线的 `66ac83b`，原文归档在
  [`v0.1-archived/2026-11-14-type-id-feature.md`](v0.1-archived/2026-11-14-type-id-feature.md)。
  该提交不在 `v0.1.0` tag 里，但正是 `mptp_rpc` 锁定并依赖的 denco revision。
- v0.2 大重构（Step 状态机 + `message` 复合层）没有迁移它，导致
  `mptp_rpc` 的 `rpc_core_v1/type-id`、`TrDataTypeId` blanket impl 与
  `im_protocol` 的 ID 表失去上游支持。
- 这是新增公开 API（trait / 类型 / feature / derive），按 workspace 约定先开
  issue 定稿，再实现。

## 定稿要点

完整语法与验收标准见 #8；这里只留稳定摘要。

1. **API 名称沿用 v0.1**：`abs_denco::type_id` 下的 `TrHasTypeId` / `TrTypeId` /
   `path_id_32/64/128` / `TypeIdEntry` / `TypeIdConflict` / `check_unique` /
   `denco_type_ids!` / `TYPE_ID_VERSION` / `HASH_ALGORITHM`；feature 名
   `type-id`、`type-id-murmur3`；derive 为 `denco_macro::TrHasTypeId`（显式派生）。
2. **版本 2**：v0.2 的 `Vec<u8>` / `&[u8]` / `Box<[u8]>` 是 Bytes 单值，不是
   v0.1 的 `seq<u8>`；因此新增 `BYTES` schema 标签，v2 ID 与 v1 **不兼容**。
3. **tag 不参与**：`#[denco(tag)]` / `#[denco(tag_width)]` 只在
   `MpStructLayout::MapTag` / `MpEnumIdentity::Tagged` 等 format 级布局下生效，
   布局是运行时 `MpFormatConfig` 的选择，不是类型 schema。
4. **Bytes 判定用隐藏 `__IS_U8`**：只有 `u8` 自身置位；`Box<u8>` / `&u8` 等透明
   转发类型保持 `false`，避免把 `Vec<Box<u8>>` 误判成 Bytes。该 const 带默认值，
   不影响手写 `impl TrHasTypeId`。
5. **`abs_str::String<A>` 在 `type-id` feature 下重新作为可选依赖**，其
   `TrHasTypeId` 等于 `str`。默认构建不拉该依赖。
6. **本轮范围只到 denco**：`mptp_rpc` 的 facade feature、blanket
   `TrDataTypeId`、golden 与 README 更新另开 issue。

## 实现位置

- `crates/abs_denco/src/type_id/`
  - `type_id_.rs`：trait、`TrTypeId`、registry、`path_id_*`、`TYPE_ID_VERSION = 2`；
  - `impls_.rs`：标量 / 字符串 / Bytes / 容器 / 指针包装的等价类；
  - `hasher/`：FNV-1a 与 Murmur3 的 const 流式实现（原生 32/64/128）。
- `crates/denco_macro/src/type_id_.rs`：复用 `schema_::parse_schema_` 的 `TypeSchema`，
  为具名 struct / enum 生成三宽度 impl；无方向位、无 transparent、无 tag。
- 测试：`crates/abs_denco/tests/type_id_.rs`、`crates/denco_macro/tests/type_id_.rs`；
  golden 由独立 Python 参考实现按 #8 §4 算出（FNV 与 Murmur 各一套）。

## 验证

已通过（2026-12-08）：

- `cargo test -p abs_denco --features type-id`
- `cargo test -p abs_denco --features type-id-murmur3`
- `cargo test -p abs_denco --no-default-features --features type-id`
- `cargo test -p abs_denco --features type-id,alloc-collections,rc,cow,std`
- `cargo test -p denco_macro --features type-id --test type_id_`
- `cargo test --workspace` / `--all-features`
- `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- `cargo doc --workspace --all-features --no-deps`
- `python3 ../format_use_imports.py --check abs_denco denco_macro`

## 不要做

- 不要把 `tag` / `tag_width` 加进指纹（会绑定 format 布局）；
- 不要恢复 v0.1 第一轮的 `TrEncodable` 附带生成、`skip_type_id`、
  `type_id = ...` 属性或 64/32 截断；
- 不要改 `mp_denco` / `json_denco` 的 wire 语义来迁就 ID；
- 不要用 `DefaultHasher` / `RandomState` / `usize` / 端序 / 地址生成 ID。

## 相关

- GitHub issue [#8](https://github.com/ljsnogard/denco.rs/issues/8)（本结论定稿处）
- v0.1 历史需求：
  [`v0.1-archived/2026-11-14-type-id-feature.md`](v0.1-archived/2026-11-14-type-id-feature.md)
- `mptp_rpc/dev-notes/type-id-denco-20261114-1945.md`（下游迁移记录，下一轮）
