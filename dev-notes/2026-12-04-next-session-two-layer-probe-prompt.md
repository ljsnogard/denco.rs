> **2026-12-04 完成**：本提示词对应的阶段 A–C 已完成；后续见
> `2026-12-04-next-session-parser-generator-prompt.md`。探针历史见 `probes/`。

# 下一个工作会话提示词：双层状态机的字节级 probe 与 JSON/MP 集成

## 0. 仓库与基线

仓库：`/root/projects/me.noli/old-cantare/denco`
当前分支：`feat/packer-reformer`
基线：当前 HEAD（包含双层状态机设计 note、事件级/配置级/tag 碰撞探针；旧单层
实现只作参考，不是目标 API）。

先执行 `git status`；不要回滚用户改动。

## 1. 必读

- `dev-notes/2026-12-04-derive-sans-io.md`：**当前设计源**（双层状态机、原语、
  生成算法、配置模型）。
- `dev-notes/2026-12-01-v0.2-sans-io-and-allocator.md`：字节层/allocator/驱动
  的长期契约；用户类型层部分已标记为历史草案。
- `dev-notes/2026-12-04-format-layer-definition.md`、`2026-12-04-split-and-allocator.md`。
- `.tmp/derive_probe/event_sm_probe.rs`：双层产品机（事件级）。
- `.tmp/derive_probe/config_sm_probe.rs`：全 Optional/空容器/order/tag。
- `.tmp/derive_probe/tag_collision_probe.rs`：tag 碰撞解决。
- `abs_denco/src/en/*`、`abs_denco/src/de/*`。
- `json_denco/src/{en,de,format_}.rs`、`mp_denco/src/{en,de,format_,tag_}.rs`。
- `json_denco/tests/`、`mp_denco/tests/` 的同步/异步驱动和现有测试。
- `denco_macro/src/lib.rs`（旧单层宏，仅参考；不要沿用它）。

## 2. 已定方案（本轮不要重新讨论）

- **双层状态机**：字节/token 层（格式相关）+ 复合 parser/generator（类型专属、
  格式无关）+ 产品机（driver 唯一入口）。
- 复合层只吃/吐 `TokenEvent` / `DecodeAction` / `EncodeAction` / `EncodeAck`
  等原语；不持有格式 codec，不出现字段类型 → 子 codec 的 GAT 投影。
- `TrEncoder<T>` / `TrDecoder<T>` 只属于字节层单值 codec；基础类型可以自由实现
  多个 `TrEncoder<T>`；驱动器需要显式 `T` 或等价消歧。
- 配置：
  - `StructLayout` = Array / MapName / MapTag / MapIndex；
  - `OptionRepr` 默认 Map = `Absent`、Array = `NullPlaceholder`；
  - `order` 默认 Array = `Fixed`、Map = `Any`；
  - 第一版 `unknown` / `duplicate` = `Error`；
  - `count` / `allow_empty` 由格式显式配置，不从 presence 推导。
- `TagWidth` 是类型级配置（第一版 derive 属性
  `#[denco(tag_width = "u16" | "u32")]`，默认 `u32`）。
- tag 碰撞解决：显式 tag 优先；计算 tag 用 FNV-1a 32，冲突时
  `FNV-1a32(name || 0x1F || salt_be32)`，salt 从 1 递增；显式重复、超值域、
  值域耗尽 → 编译错误；最终 tag 进入 parser schema。
- 同步/异步验收：同一个产品机类型，两个 driver，字节/输出完全一致。

## 3. 目标

把双层状态机从事件级 probe 推进到字节级产品机、JSON/MP token 层和宏生成；
每一步都验证同步/异步共用同一个产品机。

## 4. 分阶段工作（按顺序，每步一个小提交）

### 阶段 A：字节级玩具产品机（先 probe）

在 `.tmp/derive_probe/` 扩展现有玩具格式/产品机：

- Array + `NullPlaceholder`（null token）、全 Optional/空容器；
- MapTag 的 u16/u32 key 读写；
- count 显式配置（Exact / Range / Ignore）、空容器；
- Any / Fixed 顺序、未知/重复 `Error`；
- 1 字节窗口、命名/位置两种布局；
- 接真实 `abs_buff` 同步/异步 driver，断言同一产品机类型、相同字节/输出。

先写 probe；通过后再进入阶段 B。

### 阶段 B：JSON 产品机 + 手写 Sample parser

- `json_denco` 增加 token 层/产品机（可以先放在临时测试里手写），复用现有
  `U64*` / `Str*` / `Bytes*` codec；JSON 用 MapName（对象）。
- 手写 `Sample` 的 parser/generator（事件级），或把 `.tmp` 的 parser 接进来。
- 1 字节同步 + 真实异步 driver；错误偏移；All-Option/空容器。
- 此时不要求宏。

### 阶段 C：MP 产品机

- MP Array（位置）先做；再做 MapName / MapTag（u16/u32）。
- 复用现有 codec；tag 使用阶段前的碰撞解决结果。
- 1 字节同步 + 异步；tag u16/u32 各一条。

### 阶段 D：宏生成 parser/generator

- `Encode` / `Decode` 生成每类型的 parser/generator；第一版属性：
  `#[denco(tag_width = "u16" | "u32")]`、`#[denco(tag = ...)]`、
  `#[denco(skip)]`、`#[denco(default)]`、rename/alias。
- tag 碰撞解决在宏展开时完成；最终 tag 写进 parser 的 `match`。
- JSON/MP 双格式、1 字节、异步；与手写 parser 逐字节对比。

### 阶段 E：清理旧单层实现

- 删除/替换旧 ctx、`TrEncodeValue` / `TrDecodeValue`、薄包装；
- 确认 `StrEncoder` / `BytesEncoder` 可以多 `TrEncoder<T>`；
- 驱动器调用点显式 `T`；
- 更新文档；删除旧单层宏生成物。

## 5. 验证与验收

- `cargo test --workspace`（含新 JSON/MP/宏测试）。
- `cargo clippy --workspace --all-targets`。
- `cargo doc -p abs_denco -p json_denco -p mp_denco --no-deps`。
- `python3 ../format_use_imports.py --check abs_denco/src json_denco/src mp_denco/src`。
- 1 字节窗口：JSON、MP、宏生成物都跑。
- 同步/异步：同一个产品机类型，相同字节/输出。
- 无字段类型 → 子 codec 投影、无 ctx 闭集 where 子句。
- `StrEncoder` / `BytesEncoder` 多 `TrEncoder<T>` 编译并工作。

## 6. 不在本轮

- arena / borrowing；enum；嵌套用户类型；`unknown` 的 `Skip`/`First`/`Last`；
  完整 JSON 转义/空白；pretty；结构体字段之外的通用 map/seq 容器。

## 7. 约束

- 公共 trait/API 变更先讨论；一次提交不要过大。
- 测试用中英双语文档注释；单元测试设置超时。
- 私有函数/字段以 `_` 结尾；`mod.rs` 只导出、不写逻辑、不用 `*`。
- probe 放 `.tmp/derive_probe/`，不提交；正式测试放 `tests/`。
- 结束前跑验证命令并报告结果。

## 8. 交付物

1. `.tmp/derive_probe/` 的字节级/配置级 probe（不提交）。
2. JSON/MP 产品机与 token 层；手写 Sample parser/generator。
3. 宏生成的 parser/generator；JSON/MP 双格式测试。
4. 更新后的设计 note（只保留技术决策/算法，不写工作报告）。
5. 最终回复：设计增量、生成代码示例、验证结果、未决问题。

## 9. 开始前先确认

如果以下细节还没有在会话中确认，先问用户，不要自行改公共 API：

- `TagWidth` 属性语法与默认值（建议 `#[denco(tag_width = "u16" | "u32")]`，
  默认 `u32`）。
- tag rehash 公式（建议 `FNV-1a32(name || 0x1F || salt_be32)`，salt 从 1 开始）。
- 格式 MapTag 宽度与 parser `TAG_WIDTH` 的编译期匹配方式（建议 const/类型参数）。
- `count` / `allow_empty` 的格式默认值（Exact / Range / Ignore 的选择）。
- 用户类型层 trait 的最终名字（`TrMessage*` 还是其它）。

如果发现双层方案有硬阻塞，先记录具体阻塞点和最小复现，再停下来讨论；不要退回
旧单层方案。
