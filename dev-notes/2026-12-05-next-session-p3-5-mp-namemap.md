# 下一会话提示词：P3 收尾（P3-5）、MP NameMap 与质量收口

> **当前结论**：2026-12-05 会话已修复 3 个已知缺陷（JSON `\uXXXX`/短转义解码、
> JSON 流式末尾转义、MP `array_default` 的 `OptionRepr`），落地 MessagePack
> 无 Tag variant 表示（opt-in `MpVariantRepr::NameArray`/`IndexMin`），修复新发现
> 的「父 struct 内嵌 enum 容器 payload」解码缺陷，并完成 P3-0～P3-4（allocator
> provider、公开 `denco_decoder_in`、arena 借用输出 `&'a str`/`&'a [u8]`/
> `&'a [T]`/`&'a mut [T]`）。下一会话重点是 **P3-5 收尾、MP `NameMap`（H）设计
> 拍板与实现、以及质量收口（compile-fail/基准）**。本文件是交接提示词，不是设计
> 文档。

## 0. 仓库与基线

- 仓库：`/root/projects/me.noli/old-cantare/denco`
- 分支：`feat/packer-reformer`；基线 HEAD：`568fd5d`（提交列表见 §6）
- 工作区干净；`timeout 500 cargo test --workspace --offline` 全绿
  （27 个 test target；`denco_macro` 测试需要 nightly `allocator_api`，
  本机 nightly 1.102；bumpalo 仅 `denco_macro` dev-dependency）。
- 两个 serde 条件互操作测试：
  `cargo test -p json_denco --features serde-interop --test serde_interop_ --offline`
  （13 通过）、`-p mp_denco`（14 通过），默认测试面不跑。

## 1. 本轮已落地状态

### A. 三个已知缺陷（已修复）

- `96e4e70`：JSON 解码支持 `\r \b \f \/ \uXXXX`（含代理对，流式安全），
  编码侧补 `\r\b\f` 短转义；System.Text.Json 默认输出可解；未新增公开错误变体。
- `e03ac00`：JSON 流式编码在进入 `Close` 前冲刷 format-layer pending 转义；
  原 `#[ignore]` 缺陷测试改为常规回归（1 字节窗口字节一致）。
- `cd2e66f`：`MpFormatConfig::array_default()` 的 `OptionRepr` 改为 `Null`
  （位置布局 nil 占位），Array 布局与 rmp `to_vec` 逐字节一致。

### B. MessagePack 无 Tag variant 表示（opt-in，已实现）

- 设计/拍板：`dev-notes/2026-12-05-mp-no-tag-compat.md`（§5 六语言实测证据、
  §6 决策、§7 实施状态）。
- 实现 `d0e3cb2`：`MpVariantRepr{Tagged(默认), NameArray, IndexMin}` +
  `MpFormatConfig.variant` 字段 + `with_variant_repr` + `array_compat()` /
  `map_name_compat()`；默认 wire 完全不变（0 返工）。
- `NameArray` = `["Variant", payload]`（unit payload `nil`，与 JSON 同构）；
  `IndexMin` = `[最小宽度整数索引, payload]`（跨端索引用 `#[denco(tag = N)]`）。
- 实测：`NameArray`/`map_name_compat`/`IndexMin` 与 rmp 对应元组表示逐字节一致
  （`mp_denco/tests/serde_interop_.rs` 3 个条件用例）。
- **未做**：`NameMap`/H（rmp-serde 原生 enum：unit→`"V"`、payload→`{"V": payload}`），
  见 §2.B。

### C. 新发现缺陷 D（已修复）

- `8dda0ed`：父 struct/容器内嵌 enum 的 tuple/容器 payload 解码在末尾报
  `UnexpectedToken`。根因：tuple variant 最后一个元素后直接进 `UnionEnd`，
  把 payload 自己的 `SeqEnd` 误当 union 结束，残留 union `SeqEnd`（顶层不校验
  残留而掩盖）。修复：新增 `TupleEnd` 状态先消费 payload `SeqEnd`。
  回归：`denco_macro/tests/nested_enum_payload_.rs`（3 用例）。

### D. P3（arena/借用与 allocator 上下文，已落地 P3-0～P3-4）

- `a07da32` P3-0：`abs_denco::message::__alloc`（`AllocProvider` /
  `DefaultProvider` / `ValueProvider`，`#[doc(hidden)]`）+ `copy_*_in` 安全 arena
  拷贝 helper（`Vec→Box<[T]>→Box::leak`，无 unsafe）。
- `6ce5b1f` P3-1：生成物内部去 `A::default()`（10 处显式 + 15 处 `Into` 隐含依赖
  改经 provider），旧 `denco_decoder(config)` 签名/有效约束不变；新增隐藏入口
  `__denco_decoder_in_`。
- `a823430` P3-2：公开 `denco_decoder_in(alloc, config)`（仅「恰 1 个 allocator
  类型参数」的类型；`A: Allocator + Clone`，不要求 Default）；arena-owned
  `Vec<T,A>` / `Box<[T],A>` / `String<A>` 等分配进入传入 arena；bumpalo 仅 dev-dep。
- `9cd7dc7` P3-3/P3-4：`&'a str` / `&'a [u8]` / `&'a [T]` / `&'a mut [T]`
  （含 `Option` 包装）的 encode+decode；decode 用 arena 拷贝（leaf 即时拷贝、
  切片 SeqEnd 后 `Box::leak`），要求命名生命周期 + 恰 1 个 allocator 参数 +
  `A: 'l`；`#[denco(skip)] PhantomData<A>` 作为 allocator witness。
- 文档回填：`2026-12-01-v0.2-sans-io-and-allocator.md` §8.6、
  `2026-12-05-p2-containers-and-allocator.md` §4.5。
- **明确仍不做**：`Output = &'a mut T` 原地构造（需 placement/unsafe）、sink 路径、
  零拷贝输入借用、`&'a [Inner]` 借用切片、enum payload/容器元素借用解码、
  内层容器显式 allocator。

## 2. 下一会话任务

### A. P3-5（借用输出收尾，优先级最高，接 P3-3/4）

- `&'a [Inner]`（用户类型元素）借用切片解码：复用 `Vec<Inner, A>` 子机组合 +
  SeqEnd 后 `into_boxed_slice()→Box::leak`；注意 `#[denco(default)]` 与
  `Option<&'a [Inner]>`。
- 把借用类型支持从「仅顶层 struct 字段」放开到：容器元素位置、数组元素、
  `Box/Rc/Arc` 包装内部、enum payload（newtype/tuple/struct variant 字段）。
  需要同步 schema 门禁与 encode/decode 生成物；注意 `&'a [T]` 元素为
  `Box<[T], A>` 等嵌套组合的 allocator 传递。
- 内层容器显式 allocator（`Vec<Vec<T, A>>`）——P2 §3.2 残留；需决定
  「内层 A 是否与外层同一个 arena handle」。
- （可选）`Output = &'a mut T` 原地构造：**需 unsafe placement slot + drop
  guard，属独立优化阶段，实施前须与用户确认**；sink 路径（消二次拷贝）与
  零拷贝输入借用 `TrBorrowingMessageDecoder<'buf>` 留后续。

### B. MP `NameMap`/H（rmp-serde 原生 enum 零配置双向，需先拍板）

- 目标形状（rmp-serde 1.3.1 实测默认 wire）：unit variant → 字符串 `"V"`；
  newtype/tuple/struct variant → 单 entry map `{"V": payload}`（payload 内 struct
  布局随 `to_vec`/`to_vec_named`）。B2 实测报告：
  `.tmp/mp-compat-research/interop-report.md`（临时目录；关键 hex 与五语言矩阵
  已在 `2026-12-05-mp-no-tag-compat.md` §5 汇总）。
- 编码侧难点：derive 在 enum Start 硬编码 `WriteSeqBegin{count:2}`，产品机无法
  区分 enum 与普通 2 元序列。两条路径：
  1. 新增 union 级公开动作/事件（`EncodeAction`/`DecodeAction` 封闭枚举新增
     变体 = **breaking**），derive 改用固定形状，最干净；
  2. 产品机延迟写头 + 动作前瞻（不动公开 API，但状态机复杂/脆弱）。
  另需 unit variant 与 payload variant 形状分叉（unit 写裸字符串）。
- 前置：按 AGENTS #1 先出设计文档并让用户拍板；`MpVariantRepr` 已预留配置面，
  可新增 `ExternalTagName` 变体（对 enum 表示，与 struct layout 正交）。
- 若实现，补 mp serde-interop 条件测试：rmp `to_vec`/`to_vec_named` 的
  enum 四种形态双向逐字节一致。

### C. 质量与收口

- **compile-fail 测试**：借用类型边界（0/≥2 allocator 参数、匿名生命周期、
  `&[用户类型]` 解码、enum payload 借用、`&mut [T] + default`）目前靠手工探针
  验证，建议引入 trybuild（dev-dep）写成 ui 测试。
- **基准**：1 字节窗口大对象、`--no-run` 编译时间对比 P3 前后；P3 文档要求记录
  编译开销（本轮未严格测）。
- P2 残余（按价值排序）：三层及以上嵌套容器、`HashMap`/`HashSet` no_std 等价物、
  enum payload 的数组/借用/owned 切片与 payload 位置 `Option<容器>`。
- 收口检查命令（本轮已全绿，保持）：

```bash
cd /root/projects/me.noli/old-cantare/denco
timeout 500 cargo test --workspace --offline          # 27 targets
timeout 300 cargo clippy --workspace --all-targets --offline
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --offline
timeout 200 cargo test -p json_denco --features serde-interop --test serde_interop_ --offline
timeout 200 cargo test -p mp_denco   --features serde-interop --test serde_interop_ --offline
rustfmt --check --edition 2024 <改动文件>
cd .. && python3 format_use_imports.py --check denco
```

## 3. 注意事项

- 默认 MP wire 未变：`MapTag` 仍为 denco 私有原生布局；`MpVariantRepr::Tagged`
  是默认；`array_default()` 的 `OptionRepr` 已是 `Null`（不要再写
  `.with_option_repr(Null)` 作为必需步骤）。
- `MpFormatConfig` 新增了 `pub variant` 字段：对**结构体字面量构造**的使用者是
  breaking（仓库内均走构造器；0.x 已接受）。新增变体/字段后记得更新
  `2026-12-05-mp-no-tag-compat.md` §6/§7。
- 公共封闭枚举（`DecodeAction`/`EncodeAction`/`TokenEvent`/`MpVariantRepr`）
  新增变体视为 breaking；改前先与用户确认。
- 环境：`denco/.tmp` 下的临时产物（interop-lab、mp-compat-research、p3-plan）
  均被 `.gitignore` 忽略；跨语言环境可用
  `cd .tmp/interop-lab && ./run-all.sh`（注意 Go/Dotnet cache 需重定向到工作区）。
- 旧交接提示词已归档于 `dev-notes/v0.2-archived/`（本文件在会话开始后也应移入）。

## 4. 关键文档索引

- MP 无 Tag 设计/实测/实施：`2026-12-05-mp-no-tag-compat.md`
- 跨语言 JSON/MP 默认行为与配置映射：`2026-12-05-cross-language-json-msgpack-interop.md`
- P3 allocator/借用契约与落地回填：`2026-12-01-v0.2-sans-io-and-allocator.md` §8
- P2 容器/allocator 与 P3 入口拍板：`2026-12-05-p2-containers-and-allocator.md` §4
- serde 条件互操作矩阵：`2026-12-05-serde-interop-conditional-tests.md`
- 复合层 API：`2026-12-05-message-layer-public-api.md`
- derive 用户入口：`2026-12-05-derive-user-entry.md`

## 5. 本会话提交（新→旧，`87c7849..568fd5d`）

- `568fd5d` 文档：回填 P3 落地状态
- `9cd7dc7` P3-3/P3-4：arena 借用输出
- `a823430` P3-2：公开 `denco_decoder_in`
- `8dda0ed` 修复：父 struct 内嵌 enum 容器 payload 解码收尾
- `6ce5b1f` P3-1：生成物去 `A::default()`
- `a07da32` P3-0：provider + arena helper
- `ced802f` 文档：归档本轮交接提示词
- `fa43642` 文档：跨语言互操作补充 MP enum 无 Tag 配置
- `18c13bb` 文档：MP 无 Tag 实施状态
- `d0e3cb2` 功能：MP 无 Tag variant 表示
- `771a159` / `d07baac` 文档：B 六语言实测证据 / 设计候选与拍板
- `8c4fe9c` 文档：回填 A 三个缺陷修复状态
- `cd2e66f` / `e03ac00` / `96e4e70`：A 三个缺陷修复
