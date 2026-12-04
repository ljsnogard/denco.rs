# 下一会话提示词：P1 标量实现与 derive 宏

> 当前结论：复合层公共 API、MP/JSON 产品机、用户入口 wrapper 已完成并验证；
> P1 标量集合与 wire 映射已定稿但**尚未实现**；derive 宏**尚未开始**。下一步按
> `2026-12-05-scalar-type-set.md` §5 实现标量，然后进入 derive（阶段 D）。

## 0. 仓库与基线

- 仓库：`/root/projects/me.noli/old-cantare/denco`
- 分支：`feat/packer-reformer`
- 基线 HEAD：`809b6d6`（本会话共 33 个提交，工作区干净）
- 先执行 `git status`；不要回滚用户改动。

## 1. 设计源（按优先级）

1. `dev-notes/2026-12-04-v0.2-design.md`：主设计（§1 代码形状、§2.7 复合层/析取/
   JSON enum、§4 路线、§6 未决）。
2. `dev-notes/2026-12-04-derive-sans-io.md`：双层状态机与生成算法。
3. `dev-notes/2026-12-05-message-layer-public-api.md`：公共 API 形状（trait/原语/
   配置/错误/封闭枚举/ValueRef-only/span+scratch/wrapper）。
4. `dev-notes/2026-12-05-derive-user-entry.md`：derive 用户入口方案
   （私有生成物 + RPIT + `denco_decoder`/`denco_encoder` + format wrapper）。
5. `dev-notes/2026-12-05-scalar-type-set.md`：P1 标量集合与各格式 wire 映射
   （实现清单在 §5，未决在 §6）。
6. `probes/findings/*.md`：探针结论；`probes/` 是临时历史存档，探索结束可整删。

## 2. 已落地代码

- `abs_denco/src/message/`：`TrMessageDecoder` / `TrMessageEncoder`、原语
  （`TokenKind`/`FieldKey`/`FieldRef`/`ValueRef`/`TokenEvent`/`DecodeAction`/
  `EncodeAction`/`EncodeAck`）、`MessageConfig`、`TrMessageError`。封闭枚举、
  ValueRef-only 事件、`count: Option<usize>`。
- `mp_denco/src/message/`：raw 产品机 `MpMessageDecoder`/`MpMessageEncoder`
  （MapTag/MapName/Array 布局、enum `[variant_tag, payload]`、Option leaf/
  container/element、SkipValue、unknown/duplicate/order 策略、1 字节窗口）；
  用户入口 wrapper `MpDecoder`/`MpEncoder`（blanket `TrDecoder<P::Output>`、
  `TrEncoder<T>`）。
- `json_denco/src/message/`：raw 产品机 `JsonMessageDecoder`/`JsonMessageEncoder`
  （对象/数组/2 元数组 enum/`VariantName`/字符串转义/null/未知长度数组/
  SkipValue 宽松扫描/策略）；wrapper `JsonDecoder`/`JsonEncoder`。
- 测试：`mp_denco/tests/{message_api_,message_mp_}.rs`（6 + 30）、
  `json_denco/tests/message_json_.rs`（29）、`abs_denco` 7 单测 + doctest；
  `cargo test --workspace --offline` 全绿。

已验证能力：1 字节窗口 + 真实异步共用同一产品机、MP mixed TagWidth 与
嵌套 struct/enum、JSON enum `["VariantName", payload]`、Option（leaf/容器/元素、
Null 与 Absent）、SkipValue、unknown=Skip/duplicate First/Last/order Fixed、
用户入口 wrapper + 模拟 derive 的 RPIT 方法、1 字节 sync/async 字节一致。

## 3. 下一阶段 A：P1 标量实现（按 scalar-type-set §5）

1. **原语扩展**：`TokenKind`/`ValueRef` 加每类型变体；`ValueRef` 去 `Eq`；
   修复所有穷尽 match。注意 breaking 点：
   - 生产代码 4 处叶子分派：`mp_denco/src/message/decode_.rs::LeafDecoder::new_for_`、
     `mp_denco/src/message/encode_.rs::LeafEncoder::new_`、JSON 同位置；
   - 测试里大量 `TokenKind::`/`ValueRef::` 构造与匹配；未实现 codec 先返回
     既有错误（不 panic）。
2. **MP codec**：unsigned（复用 U64 扫描 + 范围检查）、signed（fixint+int tag，
   接受 uint tag）、u128/i128（bin16 大端 / 补码）、f32/f64、bool、char、unit。
3. **JSON codec**：符号+幅度整数（u128 累积、i128::MIN 特判）、浮点
   （`f32` Display + `parse::<f32>()`、`f64` 同）、bool 字面量、char（StrDecoder+
   标量校验）、unit。
4. **产品机 leaf 分派 + 测试**：`NeedValue{kind}`/`NeedElemOrEnd{kind}` 分派、
   1 字节 sync/async、范围/形态错误（`OutOfRange`/`InvalidChar`/
   `UnsupportedFloat`/`NumberOverflow`）。
5. **derive 映射**（阶段 D 开始时）：Rust 类型 → `TokenKind`/`ValueRef`；
   `Vec<u8>` 仍映射 `Bytes`。

每阶段保持 workspace 可编译、测试全绿；建议每阶段一个小提交。

## 4. 下一阶段 B：derive 宏（阶段 D）

用户入口方案已定（见 `2026-12-05-derive-user-entry.md`）：

- 生成物**私有** `__DencoDecode{Type}` / `__DencoEncode{Type}`；
- 用户类型 inherent 方法：
  `pub fn denco_decoder(&MessageConfig) -> impl TrMessageDecoder<Output = Self>`、
  `pub fn denco_encoder(&self, &MessageConfig) -> impl TrMessageEncoder<'_>`；
- format 产品机 wrapper 已就绪（`MpDecoder`/`MpEncoder`/`JsonDecoder`/
  `JsonEncoder`）；解码 blanket 不需要 `TrDecoder<T>` turbofish，编码调用点给一次
  `T` 锚点；
- 属性：`#[denco(tag_width = "u16"|"u32")]`（默认 u16）、`rename`/`alias`/`tag`/
  `default`/`skip`、decoder/encoder 改名属性（待实现时定语法）；
- schema：name/tag/index 三形态；variant name/tag；FNV-1a32 + salt rehash；
- parser/generator 每类型状态机 + A 风格静态子机组合（父机拦截 `Done`、
  `finish()` 取 Output）；同时接受 `FieldKey::Tag/Name/Index` 与
  `VariantTag/VariantName`；
- 建议里程碑：①单 struct（u64/str/bin/Vec/leaf Option）→ MP/JSON wrapper
  端到端 1 字节 sync/async；②enum 四 variant；③嵌套 struct/enum；
- 生成物可见性/方法签名以 `message-layer-public-api.md` §4 与用户入口文档为准。

## 5. 其它待办（P2–P5）

- **P2**：`ElemKind` 非 leaf 元素（`Vec<用户类型>`、`Vec<Option<container>>`）、
  通用 map/seq、allocator 投影（`String<&A>`/`Vec<T,&A>`）、feature 门控。
- **P3**：message trait 生命周期/allocator 泛型形状、span/sink 的 sink 路径、
  borrowing wrapper（`MpBorrowingDecoder<P,T>`）、placement。
- **P4**：JSON `\uXXXX`/代理对、float/bytes/数字边界、MP map16/32 struct 头、
  自描述格式。
- **P5**：serde 适配层（denco JSON enum 与 serde 外部标签差异、untagged 回溯
  策略、flatten、error path）。
- **迁移**：旧单层 `TrDecodable`/`TrEncodable`/ctx API 与 `denco_macro` 旧生成
  路径删除；旧 `tests/two_layer_*` 迁移到 message 层测试；`probes/` 删除时机。

## 6. 未决决策（下会话开头确认）

1. derive 属性语法细节（decoder/encoder 改名、`no_decoder`、`Vec<u8>` 是否可
   选择 seq、`tag_width` 最终是否入 `MessageConfig`）。
2. 显式 `#[denco(tag = N)]` 与 tag 碰撞 rehash 在完整产品机中的多 variant 路径。
3. MP `Option<Option<T>>` 三态（`None` vs `Some(None)`）的 present-null 表示。
4. JSON 严格 `SkipValue` 是否替换宽松扫描；`\uXXXX` 等 codec 能力。
5. EOF/收尾 API（`TrDecodeMachine::end()`）与错误构造器公开策略。
6. `MpDecodeState`/`JsonDecodeState` 一状态一 parser 假设的复用/重置。
7. wrapper 是否从 crate 根 re-export；P3 borrowing wrapper 形状。
8. `NumberRepr`/数字/浮点表示配置（延后）。

## 7. 验证命令

```bash
cd /root/projects/me.noli/old-cantare/denco
timeout 300 cargo test --workspace --offline
timeout 180 cargo clippy -p abs_denco -p mp_denco -p json_denco --all-targets --offline
# 只对改动文件跑 rustfmt；lib.rs 用 --config skip_children=true，不要全仓库 fmt
rustfmt --check --edition 2024 <改动文件>
python3 ../format_use_imports.py --check <改动目录>
RUSTDOCFLAGS="-D warnings" cargo doc -p abs_denco -p mp_denco -p json_denco --no-deps --offline
```

注意：`abs_denco` 既有 manifest 告警 `unused dependency abs_mm`，非本次引入；
单元/集成测试按仓库约定设置超时（单测 ≤1 分钟，全量 >5 分钟不需要）。

## 8. 本会话提交分览

- 探针与结论：`efe188b`（A/B 组合对比）、`d6ccbde`/`8275f96`/`d680e84`/`3a0f811`
  （P1–P4 探针）、`cc260ad`/`0f60f74` 等设计收敛。
- 公共 API 与产品机：`ea75e29`（abs_denco::message）、`2305950`（MP 产品机）、
  `570412f`/`f1d94e3`（MP 布局与策略）、`154000b`/`bd9d32a`（JSON 产品机）、
  `c5aa632`（边界用例 + SkipValue 偏移修复）。
- 用户入口：`8a3a555`（方案）、`f208321`/`b49f2e8`（wrapper + 测试 + 定稿）。
- Option 析取：`e8ec79e`/`f8e69db`（容器）、`11e1680`/`943ff93`（元素）。
- 标量：`809b6d6`（P1 标量集合与 wire 映射定稿）。
