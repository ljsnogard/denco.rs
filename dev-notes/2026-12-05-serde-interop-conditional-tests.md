# serde_json / rmp-serde 互操作条件测试（feature `serde-interop`）

> **当前结论**：denco 的 JSON / MessagePack wire 在**限定配置**下与 `serde_json` /
> `rmp-serde` 双向兼容；该兼容面以 crate feature `serde-interop` 条件测试固化，
> 默认不进入常规测试面。验证中发现的 3 个缺陷**均已修复**（`96e4e70` /
> `e03ac00` / `cd2e66f`），原先的 `#[ignore]` 已移除，缺陷用例转为常规回归；
> `UnknownPolicy::Skip` 与 `DuplicatePolicy::{First,Last}` 实际已实现（见 §5）。
> MP enum 在 `MpEnumRepr::external_name()`（H）+ 对应 struct 布局下与 rmp-serde
> **逐字节互操作**（`mp_denco/tests/enum_orthogonal_.rs` 的
> `rmp_h_zero_config_interop_`），默认 `Tagged` 表示仍不兼容（见 §4）。

## 1. 背景与动机

2026-12-05 的独立验证（临时探针）表明：对「足够简单的系统」（标量 / String /
Option / Vec / 嵌套 struct / 自由 map，不含 enum），denco 与 serde 生态的 wire
可以达到**逐字节一致 + 双向互解**。但兼容是有条件的（配置、布局、类型子集），
且依赖 serde 生态的语义（`None` 表示、字段顺序策略）。因此把探针**提升为条件
测试**而不是默认测试：

- 默认 `cargo test --workspace` 不编译/不运行这些用例（`#![cfg(feature = ...)]`）；
- 需要验证互操作时显式启用，见 §2；
- serde 相关依赖本来就在 `[dev-dependencies]`，feature 只是测试开关，不改变库的
  运行期依赖。

## 2. 运行方式

```bash
cd /root/projects/me.noli/old-cantare/denco
cargo test -p json_denco --features serde-interop --test serde_interop_ --offline
cargo test -p mp_denco   --features serde-interop --test serde_interop_ --offline
# 已知缺陷（忽略项）单独跑：
cargo test -p json_denco --features serde-interop --test serde_interop_ --offline -- --ignored
```

## 3. JSON 兼容矩阵（`json_denco` ↔ `serde_json`）

条件：`JsonFormatConfig::new(MessageConfig { order: Any, unknown: Error,
duplicate: Error, option_repr: Null })`，即 `None → null` 与 serde 对齐。

| 类型 / 情形 | denco→serde | serde→denco | wire |
| --- | --- | --- | --- |
| 标量 / String / Option / Vec 的 struct | ✅ | ✅ | 逐字节一致 |
| 嵌套 struct、`Option<struct>`、`Vec<struct>`、`BTreeMap<String, u64>` | ✅ | ✅ | 一致 |
| `Vec<u8>`（denco Bytes，JSON 数字数组） | ✅ | ✅ | 一致 |
| `char` | ✅ | ✅ | 一致 |
| 字段乱序（`OrderPolicy::Any`） | — | ✅ | 值相等 |
| 未知字段 | serde 忽略 | denco `UnknownField` | 策略差异（非 bug） |
| `OptionRepr::Absent`（`compact_default()`） | ✅（缺失 Option→None） | ❌ denco 不认显式 `null` | 单向 |
| enum | ❌ denco `["V"]` / `["V", p]` | ❌ serde 外部标签 `{"V": p}` | 不兼容 |
| NaN / ±Inf | denco 拒绝（`UnsupportedFloat`） | serde_json 写 `null`（有损） | 语义不同 |
| f64 极端量级（1e300 / 1e-7） | ✅ 语义 | ✅ 语义 | 文本不同（十进制展开 vs ryu 指数） |

## 4. MessagePack 兼容矩阵（`mp_denco` ↔ `rmp-serde`）

条件：

- `MpFormatConfig::array_default().with_option_repr(OptionRepr::Null)`
  ↔ `rmp_serde::to_vec` / `from_slice`（struct → 位置 array）；
- `MpFormatConfig::map_name_default().with_option_repr(OptionRepr::Null)`
  ↔ `rmp_serde::to_vec_named` / `from_slice`（struct → 名字 map）。

| 类型 / 情形 | Array+Null ↔ `to_vec` | MapName+Null ↔ `to_vec_named` |
| --- | --- | --- |
| 标量 / String / Option / 嵌套 / `Vec<struct>` / 自由 map | ✅ 逐字节一致 | ✅ 逐字节一致 |
| `char`、f32/f64、最小宽度整数 / 窄表示宽松性 | ✅ | ✅ |
| 字段乱序 / 未知字段 | — | ✅ Any 接受乱序；未知字段策略差异 |
| `Vec<u8>` | denco=bin；rmp 默认=数字数组，需 serde 侧 `serde_bytes` 才双向 | 同左 |
| enum（默认 `Tagged`） | ❌ denco `[u16 tag, payload]` vs rmp `{name: payload}` | ❌ |
| enum（`MpEnumRepr::external_name()` = H） | ✅ 与 `rmp_serde::to_vec` 四形态逐字节一致（unit→裸名、payload→`{name: payload}`） | ✅ 与 `to_vec_named` 同理（MapName 布局） |
| `MpStructLayout::MapTag` | ❌ denco 私有 u16 tag key；rmp 无法按名字/位置读 | 同左 |

## 5. 已修复缺陷（原 `#[ignore]` 用例已转为常规回归）

1. **JSON 流式窗口丢失字符串末尾转义** —— 已修复 `e03ac00`
   - 位置：`json_denco/src/en/str_.rs` 的 `StrEncodeMachine`：`pos_ == len` 后直接
     进入 `Close`，未冲刷 pending 转义。
   - 回归：原 `json_stream_trailing_escape_defect_` 改为「整块与 1 字节窗口字节
     一致」的普通测试，不再 `#[ignore]`。
2. **`MpFormatConfig::array_default()` 的 `option_repr` 是 `Absent`** —— 已修复
   `cd2e66f`
   - 现象：Array 布局下 `Option` 为 `None` 时省略位置占位 → wire 少一个位置，
     连 denco 自己都无法回解（`MpMessageDecodeKind::Message(MissingField)`）。
   - 修复：`array_message_config_()` 的 `option_repr` 改为 `Null`，并补 Array 布局
     `Option` nil 占位回归；原 `mp_option_repr_divergence_` 不再 `#[ignore]`。
3. **JSON 解码不支持 `\uXXXX` / `\r` / `\b` / `\f`** —— 已修复 `96e4e70`
   - 现象：System.Text.Json 默认输出的 `\uXXXX` 无法解码。
   - 回归：`json_denco/tests/message_json_.rs` 的转义用例 + STJ 风格条件测试。

> 说明：本文件此前版本称「`UnknownPolicy::Skip` / `DuplicatePolicy::{First,Last}`
> 未实现」是过时结论。实际 JSON / MP 产品机都有 `SkipValue` 跨 feed 实现，derive
> 在 `unknown = Skip` 与 `duplicate = First/Last` 时使用它（见
> `2026-12-05-enum-quality-and-tooling.md` §B3）。

## 6. 不兼容 / 需要适配层的项

- **enum**：denco 的 JSON 2 元数组与 MP `[tag, payload]` 表示与 serde 默认表示
  不同，需要适配层（自定义序列化格式或中间表示）。
- **MP `MapTag`**：denco 私有布局（FNV-1a32 tag key），跨语言互操作优先用
  `MapName` / `Array`；如需自定义整数 key，用 `#[denco(tag = N)]` 显式对齐，但
  对端仍需支持「整数 key 的 map」。
- **`Vec<u8>`（MP）**：denco 固定 bin，serde 默认数字数组；互操作需 serde 侧
  `serde_bytes`。
- **未知字段 / 重复字段策略**：denco 默认报错，serde 默认忽略；需要时用
  `UnknownPolicy::Skip` / `DuplicatePolicy::{First,Last}` 对齐（均已实现）。
  注意 MP 非自定界的 enum `wrap = Bare` 不能与这些跳读策略同时使用，见
  `2026-12-05-enum-quality-and-tooling.md` §B3。

## 7. 测试文件

- `json_denco/tests/serde_interop_.rs`（13 用例，全通过，无 `#[ignore]`）
- `mp_denco/tests/serde_interop_.rs`（11 用例，全通过，无 `#[ignore]`；
  enum H 互操作另见 `mp_denco/tests/enum_orthogonal_.rs` 的
  `rmp_h_zero_config_interop_`）
- 两个 crate 的 `[features] serde-interop = []` 仅作为测试开关；
  serde/json/rmp 依赖在 `[dev-dependencies]`，不进入库运行期。
