# 下一会话提示词：P2 剩余缺口收尾与 P3（arena/借用与 allocator 上下文）

> **当前结论**：v0.2 的 P0/P1、derive D 阶段、P2 容器（含 `Option<map/
> array/包装>`、`ElemKind::Map` 的 map 元素、enum payload 容器、容器嵌套
> 深化）均已落地并验证；嵌套与 payload 只剩少量残余组合（§3）。P3 的入口
> 形状已拍板（§2），实现留到 P3。
>
> 本文件是交接提示词，不是设计文档。P2 设计结论见
> `2026-12-05-p2-containers-and-allocator.md`（§2.1 落地状态、§2.2 Map key
> 协议、§2.4 缺口、§4 allocator、§4.5 P3 入口决策），P3 设计见
> `2026-12-01-v0.2-sans-io-and-allocator.md` 与
> `2026-12-03-format-param-and-output-ownership.md` 的 arena/借用段落，
> 格式/复合层 API 见 `2026-12-05-message-layer-public-api.md` 与
> `2026-12-05-derive-user-entry.md`。

## 0. 仓库与基线

- 仓库：`/root/projects/me.noli/old-cantare/denco`
- 分支：`feat/packer-reformer`
- 基线：`1f9f287`（本轮会话末 HEAD；提交列表见 §6）
- 工作区应干净；`cargo test --workspace --offline` 全绿。

## 1. 本轮已落地 / 收尾项

- **`Option<map>` 解码析取**：`DecodeAction::NeedMapBeginOrNull`（MP nil /
  JSON null 先探测，发 `TokenEvent::Null`，否则回退 `NeedMapBegin`）；
  derive 支持 `Option<BTreeMap/HashMap>`（value = leaf / 用户类型 / 内联
  序列），可选 map 的槽直接存内层 map，解析期间既有 `as_mut()` 路径无需
  区分 `Some(Some(map))`。
- **`Option<容器>` 家族**：`Option<[T; N]>` 复用 `NeedSeqBeginOrNull`；
  `Option<Box/Rc/Arc<T>>` 与 `Option<Box/Rc/Arc<[T]>>` 复用内层析取路径，
  完成时再套包装容器。
- **`ElemKind::Map`**：map 作为序列元素（`Vec<BTreeMap<K, V>>` 等）的协议层
  与 MP/JSON 产品机支持（普通 map 头，MP 不受 struct layout 影响）。
- **enum payload 容器**（`b1198ba`）：newtype / tuple 元素与 struct variant
  字段支持 `Vec<leaf>` / `Vec<用户类型>`（含元素 Option）、自由 map（leaf /
  用户类型 value，含可选 None）、`Box/Rc/Arc<T>` 包装；数组、借用/owned
  切片、嵌套内联序列与 payload 位置 `Option<容器>` 仍显式拒绝。
- **map 作为序列元素**（derive `ef70014`）：`Vec<BTreeMap/HashMap<K, V>>`
  （leaf / 用户类型 value）、`Vec<Option<map>>`、`Option<Vec<map>>`、外层
  `VecDeque`/`LinkedList`；`ElemKind::Map` + 元素 map 头由 token 层处理。
- **容器嵌套深化**（`1f9f287`）：内层容器种类参数化（`VecDeque` /
  `LinkedList` / `BTreeSet` / `BinaryHeap`）、内层元素 `Option`
  （`Vec<Vec<Option<T>>>`）、map value 内联序列同构支持。
- 修复：类型提取 helper 对 `Option<容器>` 的剥壳（array / owned 切片 /
  map key / map value / wrapper / seq 元素 / map 元素）。

## 2. P3 已拍板决策（2026-12-05）

见 `2026-12-05-p2-containers-and-allocator.md` §4.5，要点：

1. **arena/allocator 上下文从 parser 侧进入**：derive 生成
   `denco_decoder_in(...)`（借用输出 `denco_decoder_in(&'a Arena, config)`；
   allocator 泛型 `denco_decoder_in(alloc, config)`）。format wrapper 形状不变。
2. **保留 `denco_decoder(config)` 兼容入口**：allocator 泛型类型同时生成
   依赖 `A: Default` 的旧入口与依赖 `A: Allocator + Clone` 的新入口。
3. **零拷贝输入借用暂不做**：P3 第一阶段的 `&'a str` / `&'a [T]` 用 arena
   拷贝实现（`Vec<T, &'a A>` → `Box<[T], &'a A>` → `Box::leak`，
   安全 API，无需 unsafe）；`TrBorrowingMessageDecoder<'buf>` 留后续。
4. **本轮优先级**：先 P2 剩余缺口，再 P3。

## 3. 剩余缺口

### 3.1 enum payload 剩余组合（`b1198ba` 之后）

已支持：newtype/tuple 元素与 struct variant 字段的 `Vec<leaf>` /
`Vec<用户类型>`（含元素 Option）、自由 map（leaf / 用户类型 value，含可选
None）、`Box/Rc/Arc<T>` 包装（见 `b1198ba` 的测试）。

仍显式拒绝（清晰编译错误）：固定数组 `[T; N]`、借用切片 `&[T]`/`&mut [T]`、
owned 切片 `Box/Rc/Arc<[T]>`、嵌套内联序列 `Vec<Vec<T>>`、payload 位置
`Vec<map>` 与 `Option<容器>`（`schema_.rs` 的 `enum_schema_` 门禁）。

### 3.2 嵌套残余组合（`1f9f287` 之后）

已支持：内层 `Vec`/`VecDeque`/`LinkedList`/`BTreeSet`/`BinaryHeap`（leaf /
用户类型）、内层元素 `Option`（`Vec<Vec<Option<T>>>`）、map value 内联
序列的同构组合。

仍拒绝：三层及以上嵌套（`Vec<Vec<Vec<T>>>`）、内层显式 allocator
（`Vec<Vec<T, A>>`）、「内层集合 + 元素 Option」组合、enum payload 位置的
嵌套内联序列。其中内层 allocator 依赖 P3 的 allocator/arena 入口（§3.4）；
三层嵌套若要做，可把 `NestedSeq` 的内层元素推广为递归的嵌套描述。

### 3.4 P3：arena/借用输出与 allocator 上下文

- `&'a str` / `&'a [T]` / `&'a mut [T]` / `&'a [u8]` 解码（先 leaf，再
  用户类型元素切片）；`&'a str` 用 arena 拷贝 + `from_utf8`，切片用
  `Vec::new_in(&'a A)` → `into_boxed_slice` → `Box::leak`。
- `denco_decoder_in` 入口与 `A: Allocator + Clone`：替换生成物里的
  `A::default()`（P2 临时假设）；`Rc/Arc/BTree*` 自定义 allocator 仍受
  nightly feature 限制，继续文档化。
- 零拷贝输入借用（`TrBorrowingMessageDecoder<'buf>` / 机器保存 feed 切片）
  是后续阶段，不在 P3 第一批。
- sink 路径（消掉 token→消息层二次拷贝）与 arena 投影一起做。

### 3.5 其他

- `HashMap`/`HashSet` 的 no_std 等价物（hashbrown 适配与 feature 设计）。
- EOF/收尾 API：`TrDecodeMachine::feed` 无 end-of-input 信号（影响 JSON
  顶层裸数字与截断错误归属），见 `2026-12-05-message-layer-public-api.md`
  §10。
- MP `Option<Option<T>>` 三态（`None` vs `Some(None)`）。
- derive 属性：`no_decoder`/`no_encoder`/`skip_default`/`rename_all`/`with`
  （P5）；字段类型识别基于路径末段（`String` 别名不支持，已文档标注）。
- 重复 key/元素策略：map 按容器 `insert`、集合按容器去重，不应用
  `DuplicatePolicy`（token 层无法在不构造 K 的情况下判重）。

## 4. 建议下一步顺序

1. P3（§3.4）：先 allocator 上下文（`denco_decoder_in` + 去 `Default`），
   再 `&'a str`/`&'a [T]` arena 借用输出，再 sink；
2. 嵌套残余（§3.2）：三层嵌套、enum payload 位置的嵌套序列、内层集合 +
   元素 Option；内层 allocator 随 P3；
3. enum payload 剩余组合（§3.1）按价值补充（数组/借用/owned 切片先，
   payload `Option<容器>` 需要 schema 门禁与析取动作组合）；
4. 每阶段保持 workspace 可编译、测试全绿、小提交（提交目的写清对应设计
   文档章节）。

## 5. 验证命令

```bash
cd /root/projects/me.noli/old-cantare/denco
timeout 300 cargo test --workspace --offline
timeout 180 cargo clippy --workspace --all-targets --offline
RUSTDOCFLAGS="-D warnings" cargo doc -p abs_denco -p mp_denco -p json_denco --no-deps --offline
# 只对改动文件 rustfmt；不要全仓库 cargo fmt
rustfmt --check --edition 2024 <改动文件>
python3 ../format_use_imports.py --check <改动目录>
```

注意：单元/集成测试按仓库约定设置超时（单测 ≤1 分钟，全量 300 秒足够）。

## 6. 本会话提交（新→旧）

- P2-⑰：容器嵌套深化（内层容器种类 / 内层 Option / map value 内联序列）
  （`1f9f287`）
- P2-⑯：derive 支持 map 作为序列元素（`ef70014`）
- P2-⑮：enum payload 容器形态（Vec / map / 包装容器）（`b1198ba`）
- 文档：回填 P2 缺口落地状态与 P3 入口决策（`5a20508`）
- P2-⑭：`ElemKind::Map` 动作面与元素位置 map 支持（`82e64fe`）
- P2-⑬：derive 支持 `Option<map>/[T;N]/包装容器/owned 切片`（`312f308`）
- P2-⑫：`NeedMapBeginOrNull` 动作面与 MP/JSON 产品机（`f842fd2`）
- 重构：简化 `owned_slice_parts_` 的 let-else（`a211ed9`）

## 7. 关键文件

- `abs_denco/src/message/primitives_.rs`：动作/事件/`ElemKind`/`TokenKind`。
- `abs_denco/README.md`：解码架构选择（typed 事件 vs 自描述 token 层）与
  动作表（`...OrNull`、`ElemKind::Map` 已更新）。
- `mp_denco/src/message/decode_.rs` / `json_denco/src/message/decode_.rs`：
  产品机（容器帧、动作派发、null 析取）。
- `denco_macro/src/{schema_,decode_,encode_}.rs`：derive 生成物。
- `denco_macro/tests/derive_sansio_.rs`：端到端集成测试（52 用例）。
