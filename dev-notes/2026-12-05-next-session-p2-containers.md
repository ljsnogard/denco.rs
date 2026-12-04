# 下一会话提示词：P2 容器/allocator 与旧 API 迁移

> **当前结论**：v0.2 的 P0/P1 与 derive 阶段 D（struct / enum / 嵌套）已落地并
> 验证；下一步是 P2（通用容器与 allocator 投影）与旧单层 API 迁移。本文件是
> 交接提示词，不是设计文档；P2 的前置设计已写入
> `2026-12-05-p2-containers-and-allocator.md`（ElemKind / map-seq 范围 /
> `Option<用户类型>` / allocator 策略），设计结论以该文件与各设计文档为准。

## 0. 仓库与基线

- 仓库：`/root/projects/me.noli/old-cantare/denco`
- 分支：`feat/packer-reformer`
- 基线：本次会话末的 HEAD（提交列表见 §7）；开始前先 `git status`，不要回滚
  用户改动。
- 工作区应干净；`cargo test --workspace --offline` 全绿。

## 1. 已落地状态（本次会话）

- **P1 标量**（`2026-12-05-scalar-type-set.md` §8）：
  - `abs_denco::message` 的 `TokenKind`/`ValueRef` 覆盖
    `u8`…`u128`/`i8`…`i128`/`f32`/`f64`/`bool`/`char`/`()`/`String`/`Bytes`；
    `ValueRef`/`TokenEvent`/`EncodeAction` 去 `Eq`（保留 `PartialEq`）；
  - MP：unsigned/signed/bin16-128/float/bool/char/unit 叶子 codec，1 字节窗口
    跨 feed；`MpDecodeKind::{OutOfRange, InvalidChar}`；
  - JSON：严格 JSON 数字语法（整数 u128 幅度 + 范围检查、浮点文本 parse、
    `i128::MIN` 特判）、bool/char(); `JsonDecodeKind::{OutOfRange, InvalidChar}`、
    `JsonEncodeKind::UnsupportedFloat`；
  - 测试：`mp_denco/tests/scalar_mp_.rs`（17）、`json_denco/tests/scalar_json_.rs`
    （15），含精确 wire、范围/形态/截断错误、1 字节 sync、真实异步对照。
- **derive**（`denco_macro`，见 `2026-12-05-derive-user-entry.md` §6 与
  `2026-12-04-derive-sans-io.md` §8）：
  - `#[derive(Encode)]` / `#[derive(Decode)]` 生成私有
    `__DencoEncode{Type}`/`__DencoDecode{Type}` 与
    `denco_encoder`/`denco_decoder` inherent 入口（RPIT 隐藏）；
  - 支持具名 struct、enum 四种 variant、嵌套用户类型（泛型静态子机）；
  - 属性：`tag_width = "u16"|"u32"`（默认 u16）、`decoder`/`encoder` 改名、
    `rename`/`alias`/`tag`/`default`/`skip`；
  - 测试：`denco_macro/tests/derive_sansio_.rs`（19），覆盖 JSON/MP 三种布局、
    属性、语义错误、真实异步、嵌套/跨模块、P1 标量映射。
- **格式产品机**：MP/JSON 的 `MpDecoder`/`MpEncoder`/`JsonDecoder`/`JsonEncoder`
  wrapper、raw 机器、策略（order/unknown/duplicate/option_repr）、SkipValue 均
  沿用并已覆盖。

## 2. 下一阶段：P2 — 通用容器与 allocator 投影（部分已落地）

**已在本次会话落地**（提交见 §7）：`ElemKind` + MP/JSON 产品机、
`Option<用户类型>`、`Vec<用户类型>` / `Vec<Option<用户类型>>`、
`[T; N]` 定长数组（leaf 元素）、切片编码（`&[T]`/`&mut [T]`，leaf 元素，
`&[u8]`→Bytes）、owned 切片容器 `Box/Rc/Arc<[T],A>`（leaf 元素），
derive 允许生命周期泛型。

**仍待做**：Map 协议与 Map/Set 容器、`Box/Rc/Arc`/owned 切片容器、数组/切片
的用户类型元素、`VecDeque/LinkedList/BinaryHeap` 等其余标准容器、allocator
泛型用户类型（`A: Allocator + Default` 投影）与 P3 arena。

设计前置（需要先定，再动手）：

1. **`ElemKind` 扩展**（详细方案见 `2026-12-05-p2-containers-and-allocator.md`
   §1）：`NeedElemOrEnd` 的 `kind` 目前只表达 leaf。非 leaf 未知长度序列
   （`Vec<Inner>`、`Vec<Kind>`、`Vec<Option<容器>>`）需要独立的
   `ElemKind { Value(TokenKind), Struct{key_width}, Seq }`（**已拍板**；不动
   `TokenKind` 加入 `Mixed/Obj`）。形状发现与 `Option<用户类型>` 相同（子机
   `start()`），`Vec` 只多需要元素位置的容器形态；详见设计文件 §1/§3.3。
   这会 **breaking 修改 `DecodeAction::NeedElemOrEnd`**（0.x 已接受）。
2. **通用 map/seq**：带 Allocator 泛型参数的 `BTreeMap`/`HashMap`/
   `BTreeSet`/`HashSet`/`VecDeque`/`LinkedList`/`BinaryHeap`/`Box`/`Rc`/`Arc`，
   **以及数组/切片**（`[T; N]` 定长 owned、`&[T]` 编码、`&[T]`/`&mut [T]`
   解码走 P3 arena/placement、`Box<[T],A>` 等 owned 切片容器归 P2）；key/value
   形态与 allocator 投影（`String<&A>`/`Vec<T,&A>`）；feature 门控与
   `alloc_denco`/`mp_denco`/`json_denco` 的依赖关系。
3. **derive 容器支持**：`Vec<T, A>`、`Option<用户类型>`（方案已定，不需要形状
   属性/新 trait，见新设计文档 §3）、map/set 字段的 schema 形态（key 类型映射、
   未知 key 策略）。
4. **allocator**：字段级 allocator 参数化、seed/context、混用多种 allocator 的
   类型级配置；与 P3 借用/arena 的边界。

## 3. 并行任务：旧 API 迁移（可独立推进）

- 删除旧用户类型层 `TrDecodable`/`TrDecodeCtx`/`TrDecodeValue`、
  `TrEncodable`/`TrEncodeCtx`/`TrEncodeValue`（`abs_denco/src/de|en` 的
  `decodable_`/`encodable_`/`ctx_` 等）与旧 `two_layer_*`/`derive_probe_` 测试。
- `probes/` 整体删除（探索结束；设计结论已进 dev-notes 与正式测试）。
- 注意：删除公开 API 属 breaking，需按 AGENTS.md §1 先讨论/确认；建议先清点
  内部使用面，再分 2–3 个小提交删。
- 文档同步：`2026-12-05-message-layer-public-api.md` §9 的迁移段、
  `2026-12-04-v0.2-design.md` P0 段、README/旧文档中的过时 API 清单。

## 4. 未决决策（下会话开头确认）

1. **derive `Option<用户类型>`（已解除阻塞，P2 实现）**：父机不需要静态知道
   子机是 struct 还是 enum——在字段位置调用子机 `start()`，把返回的
   `NeedStructBegin{key_width}` / `NeedSeqBegin` 改写为对应的 `...OrNull`
   动作即可；详见 `2026-12-05-p2-containers-and-allocator.md` §3。
   `Vec<Option<Inner>>` 还需要 `ElemKind` 的容器 null 语义。
2. **`Vec<用户类型>`/`Vec<Option<容器>>`** 的 `ElemKind` 形状（见 §2）。
3. **MP Array 布局 + `OptionRepr::Absent`** 的洞语义（HolePolicy：
   TrailingOnly/NullPlaceholder/Error）；当前 derive 要求位置布局配
   `OptionRepr::Null` 或全 Required。
4. **`Option<Option<T>>` 三态**（`None` vs `Some(None)`）的 present-null 表示。
5. **EOF/收尾 API**：`TrDecodeMachine::end()` 或驱动侧 EOF 错误合成；影响 JSON
   顶层裸数字与截断错误的归属（当前数字 token 必须看到边界字节）。
6. **JSON `\uXXXX`/代理对**（P4）与 char 控制字符编码（已写 `\u00XX`）的解码
   对称性。
7. **`MpDecodeState`/`JsonDecodeState` 一状态一 parser 的复用/重置**。
8. **`NumberRepr`**（最小表示/浮点格式配置）与 MP 有符号「跨符号最短表示」
   （当前 i16=200 用 int16 而非 uint8，见 scalar §8.1）是否要改。
9. wrapper 是否从 crate 根 re-export；P3 borrowing wrapper 形状；
   `MpDecoder<P, T>` 还是新 `MpBorrowingDecoder`。
10. derive 仍未实现：`no_decoder`/`no_encoder`（当前用只 derive 单方向代替）、
    `skip_default`、`rename_all`、`with` 等 serde 对齐属性（P5）；
    字段类型识别基于路径末段（`String` 别名不支持）。

## 5. 建议下一步顺序

1. 先做 **旧 API 迁移清点**（低风险、释放维护面）：列出 `de`/`en` 旧 API 的
   内部使用点，讨论后分小提交删除；同时删 `probes/`。
2. 设计并确认 `ElemKind`（breaking）→ 实现 token 层 + 产品机 + 手写测试。
3. derive 支持 `Vec<T>` 非 leaf 元素与 `Option<用户类型>`（依赖 1/2 的决策）。
4. allocator 投影与 feature 门控（P2 后半）。
5. 每阶段保持 workspace 可编译、测试全绿、小提交（提交目的写清对应设计文档
   章节）。

## 6. 验证命令

```bash
cd /root/projects/me.noli/old-cantare/denco
timeout 300 cargo test --workspace --offline
timeout 180 cargo clippy --workspace --all-targets --offline
RUSTDOCFLAGS="-D warnings" cargo doc -p abs_denco -p mp_denco -p json_denco --no-deps --offline
# 只对改动文件 rustfmt；不要全仓库 cargo fmt
rustfmt --check --edition 2024 <改动文件>
python3 ../format_use_imports.py --check <改动目录>
```

注意：`abs_denco` 既有 manifest 告警（`unused dependency abs_mm/abs_cancel/
gen_mcf2`）非本次引入；单元/集成测试按仓库约定设置超时（单测 ≤1 分钟，全量
300 秒足够）。

## 7. 本次会话提交（新→旧）

### P2（2026-12-05 续）

- `ce446ed` P2-⑥：owned 切片容器 Box/Rc/Arc<[T], A>（leaf 元素）
- `203aec6` P2-⑤：切片编码、生命周期泛型转发与数组修复
- `8e10005` P2-④：derive 支持定长数组 [T; N]（leaf 元素）与切片编码路径
- `be9318a` P2-③：derive 支持 Vec<用户类型> 与 Vec<Option<用户类型>>
- `dbc3210` P2-②：derive 支持 Option<用户类型> 字段
- `2bcff12` P2-①：ElemKind 扩展 NeedElemOrEnd（原语 + MP/JSON 产品机）
- `7a77fc7` 设计：P2 前置（ElemKind/容器范围/Option<用户类型>/allocator）
- `b3875dd` 设计：ElemKind 拍板；数组/切片纳入 P2 范围

- `9cd0ccf` derive：P1 标量字段映射的端到端测试
- `04a8a28` derive D-③：嵌套用户类型的静态子机组合
- `03b0da8` derive D-②：enum 四种 variant 的 parser/generator
- `138b1b2` derive D-①：struct 的格式无关 parser/generator 与用户入口
- `b4ad587` P1 标量：MP 叶子 codec 与产品机分派
- `5a93a6b` P1 标量：JSON 叶子 codec 与产品机分派
- `2c43a70` P1 标量：原语扩展 TokenKind/ValueRef 全标量变体
- 设计回填：scalar/message-api/derive 文档的「实现后回填」提交（会话末）
