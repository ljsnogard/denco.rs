# 下一会话提示词：Bug 修复 + MessagePack 去 MP Tag 兼容 + P3

> **当前结论**：v0.2 的 P0/P1、derive D 阶段、P2 容器与 allocator 投影均已落地；
> 2026-12-05 会话补齐了 P2 剩余缺口（`Option<map/array/包装>`、`ElemKind::Map`、
> enum payload 容器、容器嵌套深化），并新增了 serde_json/rmp-serde 条件互操作
> 测试与跨语言 JSON/MessagePack 实测调研。**下一会话有三块工作**：
> ① 修 3 个已知缺陷；② 为 MessagePack 增加**不依赖 MP Tag** 的兼容编码/解码
> 方式（新增需求，可能引起大返工，需先设计拍板）；③ 原 P3（arena/借用与
> allocator 上下文）。本文件是交接提示词，不是设计文档。

## 0. 仓库与基线

- 仓库：`/root/projects/me.noli/old-cantare/denco`
- 分支：`feat/packer-reformer`
- 基线：`e965544`（本会话末 HEAD；提交列表见 §6）
- 工作区应干净；`cargo test --workspace --offline` 全绿（22 个 test target，
  derive 52 用例）；`cargo test --workspace --offline` 默认不跑 serde 条件测试。

## 1. 本轮（2026-12-05）已落地状态

- **P2 剩余缺口**（详见 `2026-12-05-p2-containers-and-allocator.md` §2.4/§5）：
  - `NeedMapBeginOrNull` + MP/JSON 产品机：`Option<map>` 析取；
  - derive `Option<BTreeMap/HashMap>`、`Option<[T; N]>`、`Option<Box/Rc/Arc<T>>`、
    `Option<Box/Rc/Arc<[T]>>`；
  - `ElemKind::Map`：map 作为序列元素（`Vec<BTreeMap<K, V>>` 等）；
  - enum payload 容器：newtype/tuple/struct variant 的 `Vec`（leaf/用户类型）、
    map（leaf/用户类型）、`Box/Rc/Arc<T>`；
  - 容器嵌套深化：内层 `VecDeque/LinkedList/BTreeSet/BinaryHeap`、内层元素
    `Option`、map value 内联序列。
- **serde 互操作条件测试**（`2026-12-05-serde-interop-conditional-tests.md`）：
  两 crate 新增 feature `serde-interop`（仅测试开关），
  `json_denco/tests/serde_interop_.rs`（12 通过 + 1 ignored）、
  `mp_denco/tests/serde_interop_.rs`（10 通过 + 1 ignored）；记录兼容矩阵与两个缺陷。
- **跨语言互操作调研 + 实测**（`2026-12-05-cross-language-json-msgpack-interop.md`）：
  Rust/C++/Go/C#/Java/TS 主流 JSON/MessagePack 默认行为矩阵、denco 配置映射、
  实测核对（MP 在 Array/MapName + `OptionRepr::Null` 下可与 msgpack-cxx /
  rmp-serde / Go（加选项）/ MessagePack-CSharp / TS 做到逐字节一致）。
- **P3 入口决策已拍板**（`2026-12-05-p2-containers-and-allocator.md` §4.5）：
  parser 侧 `denco_decoder_in`；保留 `denco_decoder` 兼容入口；零拷贝输入借用
  留后续；`&'a str`/`&'a [T]` 用 arena 拷贝实现。

## 2. 下一会话任务

### A. Bug 修复（优先，独立小提交）

1. **JSON 解码不支持 `\uXXXX`（以及 `\r`/`\b`/`\f`）转义**
   - 位置：`json_denco/src/format_.rs` 的字符串 Escape 分支，目前只接受
     `"`、`\\`、`n`、`t`，其余报 `JsonDecodeKind::UnsupportedEscape`。
   - 后果：System.Text.Json 默认输出（中文/emoji 全部 `\uXXXX` 转义）无法被
     denco 解码；影响「JSON 兼容 serde/其他语言」的宣称范围。
   - 验收：补 `\r`、`\b`、`\f`、`\uXXXX`（含代理对）解码；新增正常回归测试；
     实测可解 STJ 默认 JSON（可用 `.tmp/interop-lab` 的 STJ 工程验证）。
2. **JSON 流式窗口丢失字符串末尾转义**
   - 位置：`json_denco/src/en/str_.rs` 的 `StrEncodeMachine`：`pos_ == len` 后
     直接进入 `Close`，未冲刷 pending 转义。
   - 现象：1 字节窗口编码 `"abc\n"` 得到 `"abc"`；同步小窗口/异步小 demand 都
     可能触发。
   - 验收：修复后 `serde_interop_` 里 `json_stream_trailing_escape_defect_`
     去掉 `#[ignore]` 并通过（整块与 1 字节窗口字节一致）。
3. **`MpFormatConfig::array_default()` 的 `option_repr` 是 `Absent`，与设计文档
   「MP Array = Fixed + Null」矛盾**
   - 现象：Array 布局下 `Option::None` 省略位置占位，位置数组错位，连 denco
     自己都无法回解（`MissingField`）；`with_option_repr(Null)` 正常。
   - 验收：`array_message_config_()` 改为 `Null`，或更新文档/构造器语义并强制
     调用方显式选择；`serde_interop_` 的 `mp_option_repr_divergence_` 去
     `#[ignore]` 并通过；补 Array 布局 Option `Some/None` 的常规回归。

### B. MessagePack「不依赖 MP Tag」的兼容方式（新增；可能大返工）

**问题**：denco 的 MP 目前过重依赖 MP Tag：

- `MpStructLayout::MapTag` 是默认布局，struct 字段 key 是固定宽度 FNV-u16 tag；
- enum variant 用**固定宽度**整数 tag（默认 u16 `0xcd` / u32 `0xce`，
  `#[denco(tag_width)]` 控制），tag 值默认 `FNV-1a32(variant_name)`；
- 跨语言实测确认：没有任何主流 MessagePack 库默认产生/消费这种 tag；
  MapTag 实际是 denco 私有布局（该宣称已获用户认可，可保留为原生布局）。

**目标**：MessagePack 格式至少要提供**一种不依赖 MP Tag 的编码/解码方式**，
可与市面主流 MessagePack 实现兼容（msgpack-cxx、rmp-serde、Go vmihailenco、
MessagePack-CSharp、Java msgpack-core、TS @msgpack/msgpack）。

**已有基础（可直接复用）**：

- struct 的 `Array` / `MapName` 布局本身不依赖 MP Tag（位置数组 / 字符串 key），
  实测在「enum→整数字段、bytes=bin、`OptionRepr::Null`」下可与
  msgpack-cxx `MSGPACK_DEFINE`/`MSGPACK_DEFINE_MAP`、rmp `to_vec`/`to_vec_named`
  做到逐字节一致；Go 需小写 tag + `UseCompactInts(true)`（array 再加
  `UseArrayEncodedStructs(true)`）；C#/TS/Java 也有对应配置。
- 主要缺口在 **enum 的 variant 表示**与「默认布局」；`NeedVariantTag` /
  `WriteVariantTag`、`TrMessageDecoder::TAG_WIDTH`、derive 的 variant tag 生成
  都需要新的表示方式。

**必须先设计拍板（按 AGENTS #1，公共 API 变更需用户确认）**，候选方向：

1. **默认布局调整**：MP 默认改为 `Array` 或 `MapName`（MapTag 降为可选），
   或在 `MpFormatConfig` 增加 "compat preset"。
2. **enum 的无 tag 表示**（至少一种）：
   - (a) 名字字符串 + payload 的 2 元数组 `["Variant", payload]`（与 JSON 侧
     表示一致，对端可手写解析）；
   - (b) map `{ "Variant": payload }`（rmp-serde `to_vec_named` 风格）；
   - (c) 最小宽度整数索引（fixint/uint8…，而非固定 u16/u32；对端常按整数
     enum 处理，需要显式索引映射 → 可与 `#[denco(tag = N)]` 复用）；
   - (d) 字符串 variant 名作为 map key / 单值（unit variant）。
   - 需给出每种表示在主流库的默认可解析性结论（参考跨语言文档 §9），
     例如 rmp-serde enum 默认 `{variant_name: [payload]}`。
3. **Tag 的作用域**：非 MapTag 布局下完全去掉 `TAG_WIDTH`/固定宽度要求；
   enum 表示是否与 struct 布局解耦（如 `MpVariantRepr` 独立配置）。
4. **向后兼容策略**：0.x 阶段可 breaking；但需评估对现有 52 个 derive 用例、
   `#[denco(tag)]`/`tag_width` 属性、serde 条件测试的影响；若保留 MapTag，
   新方式以 opt-in 配置加入（避免大返工）。
5. **解码是否自动识别**：tag / name / index 多表示并存时是否自动探测（有歧义
   风险，优先显式配置）。

**实现范围（按拍板结果）**：

- `abs_denco`：`DecodeAction`/`EncodeAction`/`TokenEvent` 等原语扩展（若需要）；
- `mp_denco`：产品机 variant 读写、tag/name/index 分支；
- `denco_macro`：variant 表示生成、schema 校验、tag 属性语义；
- 测试：JSON/MP 往返 + 与主流库互操作；`.tmp/interop-lab` 五语言环境已就绪，
  可直接复用（含 fixtures/工程/校验脚本，临时目录不入库）；
- 验收建议：选定至少一种「无 MP Tag」MP 模式，与 msgpack-cxx / rmp-serde /
  Go / C# / Java / TS 的简单模型（struct + 标量 + Vec + Option + free map
  + bytes，外加选定 enum 表示）完成双向语义互解；能逐字节一致的组合给出证据。

**风险**：可能触发 enum/protocol/derive 的大范围返工（`TAG_WIDTH`、
`#[denco(tag)]`、测试、文档），务必先出设计文档/决策再改代码。

### C. P3（原任务，设计已确认，见 §1）

- `denco_decoder_in`（parser 侧入口；借用输出 `&'a Arena`、allocator 实例）；
- `&'a str` / `&'a [T]` / `&'a mut [T]` / `&'a [u8]` arena 拷贝实现
  （`Vec<T, &'a A>` → `Box<[T], &'a A>` → `Box::leak`，安全 API）；
- 替换生成物里的 `A::default()`；`Rc/Arc/BTree*` 自定义 allocator 继续文档化；
- sink 路径（消二次拷贝）与零拷贝输入借用（`TrBorrowingMessageDecoder<'buf>`）
  留后续阶段；
- 顺带收口 P2 残留：enum payload 的数组/借用/owned 切片、payload
  `Option<容器>`、三层嵌套、`HashMap/HashSet` no_std 等价物、EOF/收尾 API、
  MP `Option<Option<T>>` 三态、derive 属性（`no_decoder` 等，P5）。

## 3. 建议顺序

1. **先做 A（3 个 bugfix）**：风险低、独立小提交（每个 bug 一个提交 + 回归测试）；
2. **B 先设计**（输出 dev-notes 设计文档、列出候选与实测依据、拍板后再动代码）；
   可与 A 并行调研，但不要在设计未定时改公开 API；
3. **C（P3）**在 A 之后、B 设计定稿后再排期；B 若确定为 opt-in 兼容模式，
   可实现与 P3 并行（互不冲突的部分）。
4. 每阶段保持 workspace 可编译、测试全绿、小提交（提交目的写清对应设计文档章节）。

## 4. 环境与验证命令

```bash
cd /root/projects/me.noli/old-cantare/denco
timeout 300 cargo test --workspace --offline
# serde 条件互操作测试（默认不跑）
timeout 300 cargo test -p json_denco --features serde-interop --test serde_interop_ --offline
timeout 300 cargo test -p mp_denco   --features serde-interop --test serde_interop_ --offline
timeout 180 cargo clippy --workspace --all-targets --offline
RUSTDOCFLAGS="-D warnings" cargo doc -p abs_denco -p mp_denco -p json_denco --no-deps --offline
rustfmt --check --edition 2024 <改动文件>
python3 ../format_use_imports.py --check <改动目录>
```

跨语言互操作实验环境（已安装五语言工具链，临时目录不入库）：

```bash
cd /root/projects/me.noli/old-cantare/denco/.tmp/interop-lab
./run-all.sh                 # 五语言 fixtures 基线自检
# 本轮实测证据工程（临时，可复用/重建）：
#   scratch-cpp-go/  scratch-csjv-ts/  （各自 REPORT.md + run 脚本 + results/logs）
```

## 5. 注意事项

- 旧的会话交接提示词已归档到 `dev-notes/v0.2-archived/`，不要再引用根目录的
  旧 `next-session-*` 文件。
- 已知缺陷测试在 `serde_interop_.rs` 中标了 `#[ignore]`；修复后去掉 ignore，
  不要删除测试。
- `MapTag` 是 denco 私有布局的宣称已确认；B 阶段不要试图让主流库默认兼容
  MapTag，而是提供无需 Tag 的路径。
- 公共 API/配置变更（尤其 B）必须先与用户确认；跨语言验证以语义互解为主，
  字节级一致只在同配置下作为加分证据。

## 6. 本会话提交（新→旧，`b4f54b0..e965544`）

- `e965544` 文档：跨语言 JSON/MessagePack 默认行为调研与实测核对
- `492d729` 文档：serde 互操作条件测试矩阵与两个已知缺陷
- `5227665` 测试：serde_json / rmp-serde 互操作条件测试（feature serde-interop）
- 更早（P2 收尾会话）：`b4f54b0` 文档、`1f9f287` P2-⑰、`ef70014` P2-⑯、
  `b1198ba` P2-⑮、`5a20508` 文档、`82e64fe` P2-⑭、`312f308` P2-⑬、
  `f842fd2` P2-⑫、`a211ed9` 重构

## 7. 关键文档索引

- P2 容器/allocator：`2026-12-05-p2-containers-and-allocator.md`（§2.4 落地状态、
  §2.2 Map key 协议、§4 allocator、§4.5 P3 入口决策）
- serde 条件测试：`2026-12-05-serde-interop-conditional-tests.md`
- 跨语言默认行为与配置映射：`2026-12-05-cross-language-json-msgpack-interop.md`
- 复合层 API：`2026-12-05-message-layer-public-api.md`
- derive 用户入口：`2026-12-05-derive-user-entry.md`
- P3 设计：`2026-12-01-v0.2-sans-io-and-allocator.md`、
  `2026-12-03-format-param-and-output-ownership.md`
- 归档交接提示词：`v0.2-archived/`
