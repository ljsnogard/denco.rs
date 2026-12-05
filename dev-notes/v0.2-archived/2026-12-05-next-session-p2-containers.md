# 下一会话提示词：P3（arena/借用与 allocator 上下文）与 P2 剩余缺口

> **当前结论**：v0.2 的 P0/P1、derive D 阶段、P2（ElemKind / 通用容器 /
> 数组与切片 / 自由 Map / allocator 投影 / 旧 API 迁移）均已落地并验证。
> 本文件是交接提示词，不是设计文档；P2 设计结论见
> `2026-12-05-p2-containers-and-allocator.md`（§2.1 落地状态表、§2.2 Map key
> 协议、§2.4 剩余缺口、§4 allocator 现状），P3 设计见
> `2026-12-01-v0.2-sans-io-and-allocator.md` 与
> `2026-12-03-format-param-and-output-ownership.md` 的 arena/借用段落。

## 0. 仓库与基线

- 仓库：`/root/projects/me.noli/old-cantare/denco`
- 分支：`feat/packer-reformer`
- 基线：`ba7ae22`（本次会话末 HEAD；提交列表见 §6）。
- 工作区应干净；`cargo test --workspace --offline` 全绿（20 个 test target，
  `derive_sansio_` 42 个用例）。

## 1. 已落地状态

- **旧单层 API 迁移**：删除 `TrDecodable`/`TrDecodeCtx`/`TrDecodeValue`、
  `TrEncodable`/`TrEncodeCtx`/`TrEncodeValue` 及其旧测试
  （`two_layer_*`、`derive_probe_`），删除探索阶段 `probes/`；保留基础
  sans-io 层与仍被 message 层复用的叶子 codec。
- **P1 标量**：`TokenKind`/`ValueRef` 覆盖全部标量；MP/JSON 叶子 codec 含范围
  检查与 1 字节窗口跨 feed。
- **derive（方案 A）**：私有 `__DencoDecode{Type}`/`__DencoEncode{Type}` +
  `denco_decoder`/`denco_encoder` 入口；struct / enum 四种 variant / 嵌套用户
  类型 / 属性（rename/alias/tag/default/skip/tag_width/入口改名）。
- **P2 容器**（设计见 `2026-12-05-p2-containers-and-allocator.md`）：
  - `ElemKind`（Value/Struct/Seq）扩展 `NeedElemOrEnd`；
  - 序列容器：`Vec`/`VecDeque`/`LinkedList`/`BinaryHeap`/`BTreeSet`/
    `HashSet`（leaf / Option leaf / 用户类型元素；解码按容器 push/insert）；
  - Map：自由 key 协议（`NeedMapBegin`/`NeedEntryOrEnd`/`MapBegin`/`MapEnd`/
    `WriteMap*`/`WriteEntry*`），MP 不受 struct layout 影响、JSON 整数 key
    十进制；derive 支持 `BTreeMap`/`HashMap`（K = String/整数，V = leaf /
    用户类型）；
  - 数组/切片：`[T; N]`（leaf / 用户类型，固定 arity）、`&[T]`/`&mut [T]`
    编码（leaf / 用户类型）、`Box<[T], A>`/`Rc<[T], A>`/`Arc<[T], A>`（leaf /
    用户类型、`T = u8`→Bytes）；
  - 包装：`Box<T>`/`Box<T, A>`/`Rc<T>`/`Arc<T>`（leaf / 用户类型）；
  - 嵌套容器一层：`Vec<Vec<T>>`、`Vec<Option<Vec<T>>>`、
    `Option<Vec<Vec<T>>>`、`BTreeMap/HashMap<K, Vec<T>>`；
  - allocator 投影：`Vec<T, A>`、`String<A>`、`Box<T, A>`、owned 切片
    allocator；allocator 泛型用户类型 `Foo<A: Allocator + Default>`
    （解码侧补 `Default`、编码侧只需 `Allocator`，约束原样转发）。
- **本次会话验证**：`cargo test --workspace --offline` 全绿；
  `cargo clippy --workspace --all-targets --offline` 无 error；
  `RUSTDOCFLAGS="-D warnings" cargo doc`（三 crate）通过；改动文件
  rustfmt 与 `format_use_imports.py --check` 通过。

## 2. 下一阶段：P3 与 P2 剩余缺口

### 2.1 P3：借用输出与 allocator 上下文

1. **arena/借用输出**：`&'a [T]` / `&'a mut [T]` / `&'a str` 的解码需要
   decoder 侧 arena 或输入 span 供给；derive 需要入口
   `denco_decoder_in(&'a Arena, config)` 或 format wrapper 持有 arena
   （`MpBorrowingDecoder<P, T>` 形状待定）。
2. **allocator 实例来源**：P2 临时假设 `A: Default`；P3 由 decoder/arena
   上下文供给（`A = &'a Arena`），替换生成物里的 `A::default()`。
3. **Rc/Arc/BTree* 的 allocator 参数**：目前受 nightly
   `allocator_ext`/`btreemap_alloc` 限制；P3 评估是否收口或继续文档化。
4. **sink 路径**：消掉 token→消息层的二次拷贝（设计文档
   `2026-12-05-message-layer-public-api.md` §8 已定 P3 做）。

### 2.2 P2 剩余缺口（详见 P2 设计文档 §2.4）

- **enum payload 的容器形态**：newtype/tuple/struct variant 元素为
  `Vec`/数组/切片/owned 切片/map/包装容器（目前只支持 leaf 与用户类型）。
- **容器嵌套不完整**：内层再嵌套（`Vec<Vec<Vec<T>>>`）、内层非 `Vec`、
  内层元素 `Option`、内层显式 allocator、map 值嵌套容器。
- **`Option<容器>` 的 map/数组形态**：`Option<序列容器>` 已支持（复用
  `NeedSeqBeginOrNull`）；`Option<[T; N]>` 协议上也可复用
  `NeedSeqBeginOrNull`，只缺 derive 校验/生成；`Option<BTreeMap/HashMap>`
  解码需要 map-begin-or-null 的析取动作（新增 `NeedMapBeginOrNull` / 给
  `NeedMapBegin` 加 `allow_null` / 合并成 `NeedBeginOrNull { begin }`），
  编码方向不需要新动作。
- **map 作为序列元素**：`ElemKind` 没有 `Map` 变体，`Vec<BTreeMap<..>>` 需要
  动作面扩展。
- **重复 key/元素策略**：map 解码按容器 insert（后写覆盖），集合按容器去重，
  不应用 `DuplicatePolicy`（token 层无法在不构造 K 的情况下判重）。
- **std 集合 no_std 等价物**：P2 只接 std（生成物直接引用
  `::std::collections::*`）；hashbrown 适配与 feature 设计留 P3。

## 3. 未决决策（下会话开工前确认）

1. **P3 arena 形状**：`denco_decoder_in(&'a Arena, config)` vs format wrapper
   持有 arena；`&'a [T]` 的零拷贝边界（哪些元素可借用）。
2. **enum payload 容器**：是否把字段级容器状态机推广到 payload（动作面是否
   需要新变体）。
3. **`Option<map/array>`**：新增 `NeedMapBeginOrNull`/`NeedArrayBeginOrNull`
   还是复用 `NeedElemOrEnd` 的 allow_null 语义。
4. **map 作为元素**：`ElemKind` 增加 `Map` 变体（breaking）还是用独立的
   begin-or-end 动作。
5. **EOF/收尾 API**：`TrDecodeMachine::end()` 或驱动侧 EOF 错误合成（影响
   JSON 顶层裸数字与截断错误归属）。
6. **MP `Option<Option<T>>` 三态**、`NumberRepr`（最小表示/浮点格式）、
   wrapper 是否从 crate 根 re-export。
7. **derive 属性**：`no_decoder`/`no_encoder`/`skip_default`/`rename_all`/
   `with`（P5）；字段类型识别基于路径末段（`String` 别名不支持，文档已标注）。

## 4. 建议下一步顺序

1. P3 设计确认（arena/借用与 allocator 上下文入口形状）；
2. `&'a [T]`/`&'a str` 借用输出 + decoder arena（先 leaf，再用户类型）；
3. allocator 上下文替换 `A::default()`（P3），顺带收口 Rc/Arc/BTree*；
4. P2 剩余缺口按价值排序：`Option<map>` 析取 → map 作元素 → enum payload
   容器 → 容器嵌套深化；
5. 每阶段保持 workspace 可编译、测试全绿、小提交（提交目的写清对应设计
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

注意：`abs_denco` 的 v0.1 未使用依赖已在 `ba7ae22` 清理；单元/集成测试按
仓库约定设置超时（单测 ≤1 分钟，全量 300 秒足够）。

## 6. 本次会话提交（新→旧）

### 修复与 P2 容器

- `ba7ae22` 清理：移除 `abs_denco` 未使用的 v0.1 依赖
- `4866b6d` 修复：`Vec<enum>`/`Box<[enum]>` 解码把子机 SeqEnd 误判为外层结束
- `235daa4` P2-⑪：derive 支持嵌套容器（`Vec<Vec<T>>` / `Vec<Option<Vec<T>>>` /
  `BTreeMap<K, Vec<T>>`）
- `30a5b54` 文档：P2 容器/allocator 落地状态回填与 message 层原语同步
- `0b598ec` P2-⑩：derive 支持 std 集合（HashSet/HashMap）与单值包装 Box/Rc/Arc
- `bb3f4f1` P2-⑨：derive 支持自由 map（BTreeMap<K, V>）
- `d0eb24c` P2-⑧：其余序列/集合容器与数组/切片/owned 切片的用户类型元素
- `9f915b7` 文档：P2 Map key 协议回填「已拍板方案 2」与最终动作表
- `74db788` 消息层：JSON 产品机支持自由 map（整数 key 十进制策略）+ 手写测试
- `e477a60` 消息层：自由 map 原语 + MP 产品机与手写测试
- `c28df2d` P2-⑦：allocator 投影（Vec<T, A>、String<A>、allocator 泛型用户类型）

### 迁移与文档

- `c86046c` 文档同步：旧用户类型层 API 迁移状态更新为已完成
- `2f10ff1` 迁移：删除探索阶段 `probes/`
- `78e3388` 迁移：删除旧单层用户类型层 API 及依赖它的旧测试

### 更早（上一会话）

- `ce446ed` P2-⑥ owned 切片容器；`203aec6` P2-⑤ 切片编码；
  `8e10005` P2-④ 定长数组；`be9318a` P2-③ Vec<用户类型>；
  `dbc3210` P2-② Option<用户类型>；`2bcff12` P2-① ElemKind；
  `7a77fc7`/`b3875dd` P2 前置设计。
