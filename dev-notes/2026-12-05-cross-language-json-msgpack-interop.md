# 跨语言 JSON / MessagePack 默认行为与 denco 配置兼容映射（调研 + 实测核对）

> 生成时间：2026-12-05（Asia/Shanghai）
> 范围：Rust / C++ / Go / C# / Java / TS-JS 主流 JSON 与 MessagePack 库的**默认行为**，以及映射到 denco v0.2 配置空间（`MpStructLayout`、`OptionRepr`、`OrderPolicy`、`UnknownPolicy`、`DuplicatePolicy`、`JsonFormatConfig`）的兼容建议。
> 状态：§0–§8 为文档/源码调研；§9 为 2026-12-05 多语言实测核对（C++/Go/C#/Java/TS），
> 其中包含对调研结论的确认、修正与新增缺陷。实测产物为临时目录，见 §9.1。
>
> **问题跟踪（2026-12-06 起 issue-first）**：Go `int64` tag（`0xd3`）与 denco 无符号整数
> 解码的兼容缺口由 [#2](https://github.com/ljsnogard/denco.rs/issues/2) 跟踪，方案讨论与
> 定稿在 issue 内进行；本文只保留调研结论与映射建议。

**方法**：§0–§8 仅用 web 检索官方文档、官方源码、MessagePack 规范与库 README；denco 侧事实来自只读阅读本仓库源码（`abs_denco/src/message/config_.rs`、`json_denco/src/message/mod.rs`、`mp_denco/src/message/mod.rs`、`denco_macro/src/{schema_,encode_}` 等），因此正文明确区分「文档/源码声明」与「待实测」。§9 为并行的多语言实测核对（临时工程，未进仓库），对 §0–§8 的结论做确认/修正并补充新发现的缺陷。

---

## 0. 结论摘要

1. **纯 struct + 标量 + Vec + Option 的 JSON 互操作基本可行**：denco 用 `JsonFormatConfig` 的 `MessageConfig{ order:Any, unknown:Error|Skip, duplicate:Error|Last, option_repr:Null }` 即可与除「bytes/enum/大整数特例」外的 7 个 JSON 库双向互通。
2. **MP 三种布局各有天然对端**：`Array` ↔ `rmp_serde::to_vec` / `msgpack-cxx MSGPACK_DEFINE` / Go `as_array` / C# `[Key(int)]`；`MapName` ↔ `rmp_serde::to_vec_named` / `MSGPACK_DEFINE_MAP` / Go 默认 struct→map / C# `keyAsPropertyName:true` & Contractless / TS object；**`MapTag` 是 denco 私有布局（FNV tag），没有任何库默认对应**。
3. **跨语言主要不兼容项**：enum 的 wire 形状、JSON 的 bytes 语义（denco 数字数组 vs Go/C#/Java/TS base64 或对象）、128 位整数（除 rmp-serde 外无原生对端）、Date/time（ext / ISO 字符串 / 数字时间戳）、MapTag。enum 已在 2026-12-05 通过 opt-in 的 enum 正交配置（`MpEnumRepr`）覆盖全部候选表示：与 rmp-serde 可用 `MpEnumRepr::external_name()`（H：unit→`"V"`、payload→`{"V": payload}`）**零配置双向逐字节一致**；其它语言可手写 array/map 分派（见 `2026-12-05-mp-enum-orthogonal.md`）。
4. **denco 自身必须提醒的坑**：① `MpStructLayout::Array` 的 `OptionRepr` 曾是 `Absent`，`None` 字段被省略会让位置数组错位——**已修复**（2026-12-05 提交 `cd2e66f`：`array_default()` 默认改为 `Null`）；② enum 的 MP tag 是 `FNV-1a32(variant_name)&mask`（不是 0..N 序号），字段 tag/枚举 tag 都可用 `#[denco(tag = N)]` 覆盖。
5. **一个意外的好消息**：`rmp-serde` 的 `u128/i128` 正好编码为 `bin8(16)` 大端（源码 `serialize_u128 → serialize_bytes(&v.to_be_bytes())`），与 denco 的 MP 128 位表示**完全一致**，可双向。

---

## 1. denco 的 wire 事实基线（只读核对结果）

| 维度 | denco JSON | denco MP |
| --- | --- | --- |
| struct 表示 | object（字段名 key） | 由 `MpStructLayout` 选：`MapTag`（固定宽度 int tag key）/`MapName`（str key）/`Array`（位置数组，无 key） |
| 字段顺序（编码） | 声明顺序 | 声明顺序；Map 布局 key 顺序=声明顺序 |
| 字段顺序（解码） | `OrderPolicy::Any` | Map 布局 `Any`；Array 布局 `Fixed` |
| 字段 tag | — | `FNV-1a32(name) & mask`（`tag_width` u16 默认 / u32），碰撞用 `FNV-1a32(name‖0x1F‖salt)` rehash；`#[denco(tag = N)]` 显式覆盖 |
| `Option<T>::None` | `OptionRepr::Absent`（默认，省略字段）或 `Null`（写 `null`） | Absent（省略 entry/key）或 Null（写 `0xc0`） |
| 解码显式 null 的 `Option<leaf>` | **仅当 `option_repr=Null`** 才接受 `null`（产品机 `NeedValue` 分支按配置判断） | 同上（MP `NeedValue` 分支 `config.option_repr == Null` 才吃 `0xc0`） |
| 解码显式 null 的 `Option<容器/用户类型>` | `NeedStructBeginOrNull`/`NeedSeqBeginOrNull`/`NeedMapBeginOrNull` 恒接受 null（与配置无关） | 同上 |
| enum | 2 元数组 `["VariantName", payload]`，Unit payload 为 `null` | 2 元数组 `[tag, payload]`，tag 为**固定宽度**整数（u16 默认），tag=`FNV-1a32(variant_name)&mask` |
| bytes（`Vec<u8>`） | JSON 数字数组 | `bin8/16/32` |
| u128/i128 | 十进制文本，精确（`format!("{value}")`） | `bin8(16)` 大端（i128 补码） |
| 整数 | 十进制精确；u64/i64 无精度损失 | 最小编码（MP 规范建议同一对象用字节数最小的格式） |
| 浮点 | Rust `Display` = 最短往返文本，**不用指数**（如 `1e100` 会写成 100 位十进制串）；NaN/±Inf 编码报 `UnsupportedFloat` | float32/float64 原样 |
| map key | `String` 或整数（写出为带引号十进制）；bool/char/float/unit/Bytes 作 key 报错 | `MapTag` 时整数 tag，`MapName` 时 str；自由 map 支持 String/整数 |
| 未知字段 | 默认 `UnknownPolicy::Error`；`Skip` 已实现（产品机有 `SkipValue` 状态机） | 同上 |
| 重复字段 | 默认 `DuplicatePolicy::Error`；`First`/`Last` 已由 derive 生成 `SkipValue`/覆盖逻辑 | 同上 |

来源（只读仓库文件）：`abs_denco/src/message/config_.rs`、`abs_denco/src/message/primitives_.rs`、`json_denco/src/message/mod.rs`、`mp_denco/src/message/mod.rs`、`denco_macro/src/schema_.rs`、`denco_macro/src/encode_.rs`、`denco_macro/src/lib.rs`；`.tmp/interop-lab/README.md` §3.2/§6.3/§6.6 与之一致（FNV tag 表、OptionRepr 默认 Absent、enum 2 元数组）。

---

## 2. JSON 库 × 维度矩阵（默认行为）

图例：**对象** = struct/POJO 序列化为 JSON object；所有库解码都按 key 名匹配（除标注）。

| 库（版本） | struct 表示 / 字段顺序 | `null` / None | enum 默认 | 整数 / u64>2^53 / 128 位 / 浮点 | NaN / ±Inf | bytes 默认 | map key 类型 | 未知字段 / 重复 key |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **Rust `serde_json` 1.x + serde derive** | object；**序列化按声明顺序**；反序列化顺序无关（JSON 对象无序） | `Option::None → null`；`skip_serializing_if` 可省略 | **externally tagged**：newtype `{"V":payload}`、tuple/struct variant `{"V":...}`、unit `"V"`；另有 internally/adjacently/untagged 属性可选 | u64/u128 精确十进制（u128 目标类型可解析；`serde_json::Number` 本身 >u64 需 `arbitrary_precision`）；浮点 ryu 最短往返 | **f32/f64 值序列化为 `null`**（源码 `FpCategory::Nan|Infinite → write_null`）；仅 map key 非有限才报错 | `Vec<u8>` → **数字数组**（serde 默认不区分 bytes；`serde_bytes`/`rmp` 另有机制） | 对象 key 必须能转字符串；整数 key 写成带引号十进制 | 未知字段**忽略**（`deny_unknown_fields` 才报错）；duplicate struct 字段 → serde 报 `duplicate field`；`Value`/Map 后值覆盖前值 |
| **C++ `nlohmann/json` 3.11** | object；**key 按字典序存储**（`std::map`，不保留插入顺序） | `std::optional` 空 → `null`；无自动 omit | 无内建 enum 支持（需 `NLOHMANN_JSON_SERIALIZE_ENUM` 等，宏产出字符串名） | 存 `uint64_t`/`int64_t`/`double`；超出 u64/i64 范围 → 转 `double`（丢精度）；无 128 位；浮点最短往返 | **NaN/Inf → `null`**（文档明示） | `std::vector<uint8_t>` **默认当数组**（数字数组）；仅显式 `json::binary`/自定义 `BinaryType` 才是 binary，`dump()` 为 `{"bytes":[...],"subtype":...}` | 对象 key 只能是字符串（`std::map<int,V>` 需自定义/待实测） | 未知 key 在 `from_json` 中一般被忽略；重复 key 后值覆盖（待实测） |
| **Go `encoding/json` (v1)** | object；字段按声明顺序写出（官方示例 Output 印证）；嵌入字段提升 | 指针 nil → `null`；无 Option；`omitempty` 省略零值/`omitzero` | 无原生 enum：整型 → 数字；实现 `TextMarshaler` → 字符串 | uint64/int64 精确十进制；`interface{}` 数字默认 float64；**无 128 位原生**（需 `math/big`） | **NaN/±Inf 报 `UnsupportedValueError`** | `[]byte` → **base64 字符串** | string / 整数 / `TextMarshaler`；整数 key 写成带引号数字，map key **排序**输出 | 未知字段**默认忽略**（`Decoder.DisallowUnknownFields` 才报错）；重复 key 允许，后值覆盖前值（v2 迁移文档明示 v1 允许重复名） |
| **C# `System.Text.Json`** | object；按属性声明顺序；**大小写敏感**匹配 | 引用/`Nullable<T>` 默认写 `null`（`DefaultIgnoreCondition` 默认 Never） | **默认数字**（`JsonStringEnumConverter` 需显式加） | long/ulong 精确；`Int128/UInt128` 在 .NET 7+ 有支持（待实测文本行为）；double 最短往返 | 默认抛异常（需 `JsonNumberHandling` 允许命名浮点字面量）——待实测确认 | `byte[]` → **base64 字符串** | 字典 key 支持有限（string/enum/数字，待实测） | 未知属性**默认忽略**；重复属性行为待实测 |
| **C# `Newtonsoft.Json` 13** | object；按成员声明顺序（默认） | `NullValueHandling` 默认 **Include**（写 null） | **默认数字**（`StringEnumConverter` 需显式） | long/ulong 精确；`BigInteger` 支持；JS 端 2^53 问题同其他 | 默认写 `NaN`/`Infinity` 字面量或字符串（待实测；非标准 JSON） | `byte[]` → **base64 字符串** | 字典 key 支持 string/int/enum 等（默认转字符串） | 未知属性默认忽略；重复 key 后值覆盖（待实测） |
| **Java Jackson `databind` 2.23** | object；属性发现顺序（2.x 默认不排序；Jackson 3 的排序默认变化待核对） | 默认**包含 null**（`JsonInclude.Include.ALWAYS`） | **enum `name()` 字符串**（`WRITE_ENUMS_USING_TO_STRING`/`WRITE_ENUMS_USING_INDEX` 默认 false） | long 精确；`BigInteger` 支持；浮点默认 double；`USE_BIG_DECIMAL_FOR_FLOATS` 默认 false | 默认写非标准 `NaN`/`"NaN"`（待实测，`QUOTE_NON_NUMERIC_NUMBERS`） | `byte[]` → **base64 字符串**（`ByteArraySerializer` 源码明示） | Map key 支持标量（默认转字符串）；enum key 默认 name | 未知属性**默认报错**（`FAIL_ON_UNKNOWN_PROPERTIES(true)`，Java 侧最严格）；树模型重复 key 后值覆盖，POJO/Map 不在该 feature 覆盖范围（待实测） |
| **TS/JS 原生 `JSON`** | object；属性插入顺序（整数样式 key 会被重排到前面，规范行为） | 无 Option：`undefined` 的对象属性**省略**，数组元素 → `null`；`null` 保留 | 无原生 enum（通常约定字符串或数字） | **全部 number=IEEE754 double**：>2^53 整型丢精度；`BigInt` 直接 `TypeError`；无 128 位 | **NaN/±Inf → `null`**（MDN 明示） | `Uint8Array` 无特殊处理：按下标枚举成普通对象 `{"0":..}`（推断，待实测） | 对象 key 只能是字符串（数字 key 被强制转字符串） | 未知 key 保留在对象里；`JSON.parse` 重复 key **后值覆盖**（JS 对象/CreateDataProperty 语义） |

---

## 3. MessagePack 库 × 维度矩阵（默认行为）

| 库（版本） | struct 默认表示 | key 类型 | enum 默认 | `None`/nil | bytes 默认 | 整数编码 | ext | 字段顺序 | 未知/重复 key |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **Rust `rmp-serde` 1.3 `to_vec`** | **array**（按字段位置，紧凑表示；官方 `to_vec` 文档：structs are serialized as arrays） | 无 key | **单 entry map：`{variant_name: [payload...]}`**，无 payload 时空数组（官方 Serializer 文档） | `None → nil` | `Vec<u8>` **默认数字数组**（serde 默认不区分 bytes；需 `serde_bytes` 或 `Serializer::with_bytes(BytesMode::ForceAll)`） | 最小编码（`serialize_u64 → encode::write_uint`） | 支持（`MSGPACK_EXT_STRUCT_NAME`）；**u128/i128 = `bin8(16)` BE**（源码 `serialize_u128 → serialize_bytes(&v.to_be_bytes())`） | 位置顺序 = 字段声明 | struct array 布局：长度不匹配/多余元素行为待实测；unknown map key 忽略（待实测） |
| **Rust `rmp-serde::to_vec_named`** | **map**，key 为字段名字符串（官方文档：Resulting message will contain field names） | str | 同上 | 同上 | 同上（`to_vec_named` 不改变 bytes 表示） | 同上 | 同上 | 声明顺序 | 同上（Map 布局 unknown key 忽略待实测） |
| **C++ `msgpack-cxx` 7.0 `MSGPACK_DEFINE`** | **array**（默认）；定义 `MSGPACK_USE_DEFINE_MAP` 后变 map；`MSGPACK_DEFINE_MAP` 固定 map（官方 wiki v2.0；7.0 行为待实测） | 无 key（array）/ 字段名 str（map），可用 `MSGPACK_NVP` 改 key | `MSGPACK_ADD_ENUM` → **整数**（正/负 int family） | `nil_t`；`std::optional`/smart ptr 空 → nil | `std::vector<unsigned char>`/`char`/`std::array<char>` → **bin**（wiki 适配表） | 官方未逐条声明；按 MP 规范建议「最小字节数」（待实测） | 支持 `msgpack::type::ext`/`ext_ref` | array 按声明顺序；map 按成员名 | array convert 对长度/多余元素、map unknown key、重复 key 均待实测 |
| **Go `vmihailenco/msgpack/v5`** | **map（字段名 str key）**（README 示例：`\x82\xa3Foo\xa5hello\xa3Bar\xa0`）；`as_array` tag 或 `UseArrayEncodedStructs(true)` 才 array | str（struct 默认）/ 任意（原生 map） | 无原生 enum：整型 → 整数；stringer 不参与 | 指针 nil → nil；`omitempty` 省略零值 | `[]byte` → **bin**（`Encode` 对 `[]byte` 走 `EncodeBytes`） | **默认非最紧凑**：带宽度类型按宽度写（`int64 → 0xd3` 固定 8 字节，`EncodeInt64`）；`UseCompactInts(true)` 才最小编码（源码 `encodeInt64Cond`/`EncodeInt64`/`EncodeInt`） | 支持 ext（`RegisterExt`）；`time.Time` 走 ext（待实测具体 type） | 声明顺序 | 未知字段默认忽略（`DisallowUnknownFields` 选项存在）；重复 key 行为待实测 |
| **C# `MessagePack-CSharp` 3.1.12 `[MessagePackObject]+[Key(int)]`** | **array**（key=索引位置） | 无 key | **默认整数**（`EnumAsString=true`/formatter 才字符串） | `null → nil`；non-nullable 注解默认拒绝 nil | `byte[]` → **bin** | writer 走「most compact form possible」（v3/v4 README；v4 另提供 `WriteForcedInt32` 强制宽度） | DateTime → timestamp ext `-1`（v4 README；v3 待实测）；自定义 ext | 索引顺序（Key 可跳号，缺失补 nil） | 未知成员忽略/跳过；array 尾部元素按 README 循环 `Skip`；重复 key 待实测 |
| **C# `MessagePack-CSharp` `[Key(string)]` / `keyAsPropertyName:true` / `ContractlessStandardResolver`** | **map（成员名 str key）**（README 明示） | str | 同上（整数） | 同上 | 同上 | 同上 | 同上 | 声明顺序 | 同上 |
| **Java `msgpack-core` 0.9.12** | **无自动 POJO 映射**：只有 `MessagePacker/MessageUnpacker` 原语 + `Value` 树，struct/map/array 头由调用方手写（`MessagePack.java` API 文档） | 手写：str 或整数均可 | 无（调用方自己 pack 数字/字符串） | `packNil` | `packBinary` → bin | `packLong/packInt` 通常按范围选紧凑格式（待实测） | `packExtensionType` | 由调用方决定 | 由调用方决定（无自动策略） |
| **TS `@msgpack/msgpack` 3.1.3** | **map（对象属性名 str key）**（README 映射表：Object → map family → Object） | str（对象）；decode 默认 `mapKeyConverter` 只接受 string/number，否则抛错 | 无原生 enum（number/string 由调用方决定） | `null` 与 `undefined` **都 → nil**（README *1），解回 `null` | `ArrayBufferView`（含 `Uint8Array`） → **bin** | number（53-bit int）→ int family；其余 number → float family；**`useBigInt64:false` 默认**，bigint 不支持；整数按最小格式（推断，待实测） | `Date` → **timestamp ext**；自定义 `ExtensionCodec` | 对象插入顺序 | decode map 重复 key → 后者覆盖（JS 对象赋值）；`ignoreUndefined:false` 默认（undefined 编码为 nil） |

---

## 4. 「对端默认行为 → denco 最佳配置」映射表

图例：**★双向**（配置下双方互解、语义等价）/ **←** 仅 denco 解对方输出 / **→** 仅对方解 denco 输出 / **适配** 需适配层 / **✗** 不兼容。

### 4.1 JSON

| 对端 & 默认行为 | denco 配置 | 方向 | 说明 |
| --- | --- | --- | --- |
| Rust `serde_json` struct（object、None→null、未知忽略） | `JsonFormatConfig::compact_default()` + `message.option_repr = Null` | ★（struct/标量/Vec/map） | 字段名一致即可；字段顺序无关。schema 有版本差时把 `unknown` 设 `Skip`（serde 默认忽略未知字段，反之 denco 默认 Error）。 |
| 同上但 `None` 被 `skip_serializing_if` 省略 | `compact_default()`（Absent）或 Null 都可解（缺字段即 None） | ★ | 编码方向要与对端约定一致：denco Absent 省略、Null 写 null。 |
| Rust serde enum（externally tagged `{"V":payload}`） | 无 | ✗/适配 | denco enum=`["V",payload]`，形状不同；需两端自定义 Serialize/Serialize 或避免 enum。 |
| nlohmann/json（key 字典序、NaN→null、vector<uint8_t> 数字数组、u64 超界转 double） | `compact_default()` + `option_repr=Null`；bytes 用 `Vec<u8>`（数字数组） | ★（普通 struct/bytes） | 字段名需与 C++ 侧 `to_json/from_json` 一致；顺序无关（denco `Any`）。NaN/Inf：denco 拒绝、nlohmann 输出 null，**NaN 语义不互通**；>u64 整数会变 double，**大整数不互通**。 |
| Go `encoding/json` struct（object、指针 nil→null、未知忽略、duplicate 后者胜） | `compact_default()` + `Null` +（按需）`unknown=Skip`、`duplicate=Last` | ★（struct/标量/Vec/map） | Go 侧 `omitempty` 省略非 Option 零值 → denco 需 `#[denco(default)]` 或该字段必填。 |
| Go `[]byte` → base64 | 无直接配置 | ✗/适配 | denco JSON bytes 是数字数组；需 Go 自定义 `MarshalJSON`/`UnmarshalJSON`（或 base64↔`Vec<u8>` 适配字段）。 |
| Go 无 enum：int→数字 | 无 | ✗/适配 | denco enum 是 2 元数组；建议 wire 用整数 discriminant 字段（denco 侧不写 enum）。 |
| C# STJ POCO（object、null 全写、enum 数字、byte[] base64、未知忽略） | `compact_default()` + `Null` | ★（struct/标量，enum/bytes 除外） | 属性名大小写敏感，需与 denco 字段名完全一致。 |
| C# STJ `byte[]`、`enum` | 无 | ✗/适配 | base64 vs 数字数组；enum 数字 vs 2 元数组。 |
| Newtonsoft POCO（null 默认 Include、enum 数字、byte[] base64） | `compact_default()` + `Null` | ★（struct/标量） | 同上；未知属性默认忽略 → denco 侧 `Skip` 用于版本差。 |
| Jackson POJO（null 默认写出、enum name 字符串、byte[] base64、**未知属性默认报错**） | `compact_default()` + `Null` | ★（struct/标量） | Jackson 默认比 denco 更严：**denco 不能给 Jackson 多字段**；反向 denco 默认 Error 也与之一致。enum/bytes ✗。 |
| TS `JSON.stringify`（NaN→null、undefined 属性省略、bytes 非数组、数字 double） | `compact_default()` + `Null` | ★（struct/标量，u64>2^53/bytes 除外） | `undefined` 省略 ≈ denco Absent，但**关键差别在解码**：TS 输出 `null` 时 denco 需 Null。 |

### 4.2 MessagePack

| 对端 & 默认行为 | denco 配置 | 方向 | 说明 |
| --- | --- | --- | --- |
| `rmp-serde::to_vec`（struct→array） | `MpFormatConfig::array_default().with_option_repr(Null)` | ★ | 双方都按位置；**必须 Null**（Array 布局下 Absent 省略 Optional 字段会导致后续位置错位——denco 编码 count 只数 present 字段）。 |
| `rmp-serde::to_vec_named`（struct→map str key） | `map_name_default().with_option_repr(Null)` | ★ | 字段名一致；顺序无关。 |
| `rmp-serde` enum（实测默认形状 H：unit→`"V"`、payload→`{"V": payload}`） | `.with_enum_repr(MpEnumRepr::external_name())`（+ Array 布局对齐 `to_vec`、MapName 布局对齐 `to_vec_named`） | ★**逐字节** | 2026-12-05 enum 正交化实现后，rmp `to_vec`/`to_vec_named` 的四 variant 形态与 denco H wire 逐字节一致、双向可解（feature `serde-interop` 测试 `rmp_h_zero_config_interop_`）；`MpEnumRepr::auto()` 还可解码 NameArray/IndexMin/NameMap/Tagged 等混合输入。 |
| `rmp-serde` `Vec<u8>`（默认数字数组） | 无（denco 侧 bytes=bin） | 适配 | rmp 侧用 `serde_bytes` 或 `Serializer::with_bytes(BytesMode::ForceAll)` 强制 bin；否则双向都失败。 |
| `rmp-serde` u128/i128（`bin8(16)` BE） | 默认即可（denco u128 也是 `bin8(16)` BE） | ★ | 罕见的完全一致项，可放心互操作。 |
| `msgpack-cxx` `MSGPACK_DEFINE`（array） | `array_default().with_option_repr(Null)` | ★ | 要求字段数与顺序一致；C++ enum 是整数 → 用整数判别字段替代 enum。 |
| `msgpack-cxx` `MSGPACK_DEFINE_MAP`/`MSGPACK_USE_DEFINE_MAP`（map str key） | `map_name_default().with_option_repr(Null)` | ★ | key 名与 denco 字段名一致。 |
| `msgpack-cxx` `std::vector<uint8_t>`（bin） | 默认（`Vec<u8>`=bin） | ★ | C++ enum/msgpack ext（Date 等）✗。 |
| Go `vmihailenco` 默认 struct→map(str key) | `map_name_default().with_option_repr(Null)` | ★ | Go 默认定宽整数（如 `int64`→0xd3）**仅是字节不同**：denco 解码按值做范围检查，语义可互解（待实测确认范围检查接受任意宽度）。 |
| Go `vmihailenco` + `as_array`/`UseArrayEncodedStructs` | `array_default().with_option_repr(Null)` | ★ | 同上。 |
| Go `[]byte` → bin | 默认 | ★ | 与 denco MP bytes 一致（`Vec<u8>`↔`[]byte`）。 |
| Go 无 enum（整型→整数） | 无 | ✗/适配 | 建议整数判别字段。 |
| C# `[MessagePackObject]+[Key(int)]` → array | `array_default().with_option_repr(Null)` | ★ | Key 必须是 0..N 连续（或与 denco 字段顺序一致）；denco 不写 key。 |
| C# `[Key(string)]`/`keyAsPropertyName:true` → map str key | `map_name_default().with_option_repr(Null)` | ★ | 属性名=denco 字段名。 |
| C# `ContractlessStandardResolver` → map 成员名 | `map_name_default().with_option_repr(Null)` | ★ | 同上（注意 Contractless 还依赖成员顺序版本稳定）。 |
| C# enum（默认整数） | 无 | ✗/适配 | 同上。 |
| C# `Int128/UInt128`（3.x 支持，wire 待实测） | 待定 | 待实测 | 若 wire 是 bin16 BE 则可能★；否则适配。 |
| Java `msgpack-core`（手写 map/array + `Value`） | 由对端手写决定：手写 str-key map → `MapName`（★）；手写 array → `Array`+Null（★）；手写 int-key map → `MapTag`+`#[denco(tag=N)]`（★，但需对端知道 tag） | ★/适配 | msgpack-core 没有「默认 struct 表示」，互操作成本=对端手写约定。 |
| Java Jackson msgpack dataformat | 资料可靠性不足 | 待实测 | 预期：POJO→map(str key)、byte[]→bin、enum name；需实测确认。 |
| TS `@msgpack/msgpack` 对象→map(str key) | `map_name_default().with_option_repr(Null)`（若对端省略 undefined 键也可 Absent） | ★（struct/标量） | TS `undefined` 默认编码为 nil（`ignoreUndefined:false`）→ denco 用 Null；若 TS 设 `ignoreUndefined:true` 则 denco 用 Absent。 |
| TS `Uint8Array` → bin | 默认（`Vec<u8>`） | ★ | 与 denco MP bytes 一致。 |
| TS `Date` → timestamp ext(-1) | 无 | ✗/适配 | denco 无时间类型/ext 支持；改用 i64/字符串字段。 |
| TS `bigint`（`useBigInt64:true`）→ int64/uint64 | 默认（u64 字段） | ★/← | decode 侧 denco 可解；但 TS 只能表示 ≤u64，denco u128 不行。 |
| TS 53-bit int → int family；>2^53 的 number → float family | 默认 | ←/适配 | denco 解 u64 大值没问题；但 TS 侧自身精度丢失。 |
| **任意对端 → denco `MapTag`** | `map_tag_default().with_option_repr(Null)` + 每字段 `#[denco(tag = N)]` 对齐对端整数 key | 适配 | 无库默认写 FNV tag；只有「对端愿意手写 int-key map 且 key 值由 denco 约定」时才可行（Go `map[uint16]RawMessage`、Java `Value` map 遍历、TS 数字属性名）。C# `[Key(int)]` 是 **array 索引**，不能读 MapTag 的 int-key map。 |

---

## 5. 不可兼容项及原因（重点）

| 项目 | 原因（双方默认） | 可行出路 |
| --- | --- | --- |
| **enum** | 各语言默认形状不统一：denco JSON=`["V",payload]`、MP 默认=`[FNV_u16_tag,payload]`；rmp-serde 默认 H=`unit→"V"/payload→{"V":payload}`；Go/Java/C#/C++/TS 默认=int 或 string name；C# union=`[tag,object]` | **MP 侧已解决（opt-in）**：`MpEnumRepr` 正交配置覆盖 Array2/Map1/Bare × Tagged/Name/IndexMin × unit 四形状，rmp-serde H 零配置逐字节双向；其它语言仍需对端手写分派。JSON 侧仍为固定 `["V",payload]`。 |
| **128 位整数** | 仅 Rust `serde_json`（十进制）与 `rmp-serde`（bin16 BE）原生支持；C++/Go/Java/TS 无原生 128 位；JS number/BigInt 最多 u64 | JSON 用十进制文本 + 对端 `BigInteger`/字符串；MP 用 bin16 + 对端 `[]byte`/BigInteger 适配；或统一降级为 u64/字符串。 |
| **JSON bytes** | denco=数字数组；Go/C#(STJ/Newtonsoft)/Java(Jackson)=base64；TS `Uint8Array`→下标对象；仅 Rust serde_json、C++ nlohmann 默认是数字数组 | 对端自定义序列化器（base64↔数组），或改用 MP 传二进制。 |
| **MP bytes** | 唯一注意：rmp-serde 默认把 `Vec<u8>` 编成数字数组（不是 bin），其余主流库默认 bin | rmp 侧 `with_bytes(ForceAll)` / `serde_bytes`。 |
| **Date/time** | denco 无时间类型：C#/Go/TS 默认 timestamp ext(-1)，Java Jackson 默认数字时间戳，Newtonsoft/ISO 字符串 | 用 i64（epoch）或字符串字段，双方显式约定。 |
| **ext 类型** | denco MP 无 ext 抽象（除 128 位借用 bin，不是 ext） | 不支持；数据模型避开。 |
| **MapTag 布局** | denco 私有：FNV-1a32(name)&0xffff 固定宽度 u16 tag key；无库默认产生 | 用 `#[denco(tag=N)]` + 对端手写 int-key map，或改 MapName/Array。 |
| **NaN/±Inf** | denco JSON 编码报错；serde_json/nlohmann/JSON.stringify→null；Go→错误；Jackson/Newtonsoft 非标准字面量 | JSON 上禁止非有限浮点；或用字符串/哨兵值约定。 |
| **u64>2^53 走 JS** | JS number 是 double | 双方约定十进制字符串，或该值只在不经过 JS 的链路上使用。 |
| **Jackson 的严格未知字段** | Jackson 2.x `FAIL_ON_UNKNOWN_PROPERTIES=true`，与其它库相反；denco 加入新字段的版本升级会直接 400 | 固定 schema 或 Jackson 侧配置；denco 侧不能解决对端严格性。 |
| **denco `OptionRepr::Absent` + MP Array** | denco 编码只数 present 字段 → None 被省略 → 位置数组错位；解码端按索引映射 | **已修复**（`cd2e66f`）：`array_default()` 默认 `Null`；显式 `Absent` 仍可用于非位置布局。 |

---

## 6. 「文档声明」vs「需实测确认」清单

### 6.1 已有官方文档/源码直接支撑（可信度高）
- serde enum 默认 externally tagged（serde.rs 官方页）。
- serde_json：非有限浮点值序列化为 `null`（源码 `ser.rs` 的 `FpCategory::Nan|Infinite → write_null`）；Map 在未开 `preserve_order` 时按 key 排序（`Map::sort_keys` 文档）。
- rmp-serde：`to_vec` structs as arrays、`to_vec_named` 含字段名 map（官方文档）；enum=单 entry map，key 为 variant name（官方 Serializer 文档）；`Vec<u8>` 默认数组（crate 文档「Efficient storage of &[u8]」）；u128=`to_be_bytes`（源码）。
- nlohmann：object key 字典序（`object_t` 文档）、NaN/Inf→null（`number_float_t` 文档）、`vector<uint8_t>` 默认数组与 binary_t 的 `{"bytes","subtype"}` dump（`binary_t`/`dump` 文档）、整数超 u64→double（number_handling 文档）。
- msgpack-cxx：`MSGPACK_DEFINE` 默认 array、`MSGPACK_USE_DEFINE_MAP`/`MSGPACK_DEFINE_MAP` → map、`MSGPACK_ADD_ENUM`→整数、`vector<unsigned char>/char`→bin（官方 wiki v2.0 适配表）。
- Go `encoding/json`：`[]byte`→base64、nil slice→null、map key 类型与排序、NaN/Inf 报错（pkg.go.dev 官方文档）；未知字段默认忽略（`decode.go` 文档注释）；v1 允许重复名（官方 v2 迁移说明）。
- vmihailenco：默认 struct→map 字段名（README 示例字节）；`UseArrayEncodedStructs`/`as_array`；`UseCompactInts` 为 opt-in、默认按宽度固定编码（`encode_number.go` 源码）；`[]byte`→`EncodeBytes`（`encode.go` 源码）。
- MessagePack-CSharp：`[Key(int)]`→array、`[Key(string)]`/`keyAsPropertyName`→map、Contractless→成员名 map、enum 默认整数（`EnumAsString` 才字符串）、`byte[]`→bin、DateTime→timestamp ext(-1)、writer「最紧凑」（Cysharp/MessagePack-CSharp README；v3↔v4 wire 不变）。
- Jackson：`FAIL_ON_UNKNOWN_PROPERTIES(true)`、`FAIL_ON_READING_DUP_TREE_KEY(false)`（树模型后值覆盖）、`WRITE_ENUMS_USING_INDEX(false)`、`WRITE_ENUMS_USING_TO_STRING(false)`（源码）；`byte[]`→base64（`ByteArraySerializer` 源码注释）。
- msgpack-core：只有 `MessagePacker/MessageUnpacker/Value` 原语，无对象映射（`MessagePack.java` 文档）。
- MDN：`JSON.stringify` 中 NaN/Infinity→null、BigInt 抛 `TypeError`。
- @msgpack/msgpack：映射表（null/undefined→nil、53-bit int→int family、其他 number→float、ArrayBufferView→bin、Object→map、Date→timestamp ext、`useBigInt64:false` 默认、`ignoreUndefined:false` 默认、`sortKeys:false` 默认）。
- MessagePack 规范：Integer 范围 `[-2^63, 2^64-1]`；「serializers SHOULD use the format which represents the data in the smallest number of bytes」（整数最小编码的规范依据）；timestamp 为 ext type `-1`；map key 可为任意对象。

### 6.2 需实测确认（本轮未跑代码，交由并行实测核对）
1. `serde_json` 把 `u128`/`i128` 反序列化进 `u128` 目标（`Value::Number` 在未开 `arbitrary_precision` 时表示不了 >u64）。
2. rmp-serde：struct array 布局对「元素数不匹配」的行为；Map 布局未知/重复 key 行为。
3. nlohmann：重复 key、未知 key、`std::map<int,V>` 是否可序列化、`18446744073709551616` 之类超界值→double 的实际往返。
4. msgpack-cxx 7.0：`MSGPACK_DEFINE` 是否仍默认 array；整数是否最小编码；array convert 对长度不匹配/多余元素、map unknown/重复 key 的容忍度。
5. vmihailenco：struct 字段经 `getEncoder` 后是否都走「定宽」路径（源码显示 `int64` 走 `encodeInt64Cond`→`EncodeInt64`，需实测）；`time.Time` 的具体 ext；未知/重复 key。
6. System.Text.Json：NaN/Inf（预期抛错）、重复属性、非 string 字典 key、`Int128/UInt128` 文本。
7. Newtonsoft：enum 默认数字（文档核对）、非有限浮点、重复 key。
8. Jackson：POJO/Map 的重复 key 行为、`Map<TKey,V>` 非 string key、NaN/Inf 默认输出、Jackson 3 的 `SORT_PROPERTIES_ALPHABETICALLY` 默认变化（社区报告 Jackson 3 默认 true，需官方确认；本环境是 2.23）。
9. MessagePack-CSharp 3.1.12：DateTime 默认是否是 timestamp ext(-1)（v4 README 明示，v3 需核对）、未知字段/重复 key、`Int128/UInt128` 的 wire。
10. msgpack-core：`packLong/packInt` 是否最小编码；Jackson msgpack dataformat 的默认 POJO/bytes/enum 行为（资料可靠性不足）。
11. @msgpack/msgpack：整数是否最小编码、原生 `Map` 是否支持（README 示例是用 ExtensionCodec 自定义，暗示不原生）。
12. TS `JSON.stringify(Uint8Array)` 的实际输出（推断为 `{"0":..}` 对象）。
13. denco 自身：`Array` + `Absent` 的错位是否如源码推断（应由实测核实）；`NeedValue` 在 `Absent` 下拒绝显式 null（同上）。

---

## 7. 引用链接（标注类型）

**Rust**
- Serde 官方《Enum representations》（外部标签默认）：https://serde.rs/enum-representations.html
- serde_json `Map` 文档（`preserve_order` 未开时排序）：https://docs.rs/serde_json/latest/serde_json/struct.Map.html
- serde_json 源码 `ser.rs`（非有限浮点→null）：https://raw.githubusercontent.com/serde-rs/json/master/src/ser.rs
- rmp-serde crate 文档（bytes 默认数组、enum 单 entry map）：https://docs.rs/rmp-serde/latest/rmp_serde/
- rmp-serde `to_vec_named` 文档：https://docs.rs/rmp-serde/latest/rmp_serde/encode/fn.to_vec_named.html
- rmp-serde `Serializer` 文档（struct as tuple 默认、`with_struct_map`、`with_bytes`）：https://docs.rs/rmp-serde/latest/rmp_serde/encode/struct.Serializer.html
- rmp-serde 源码 `encode.rs`（`serialize_u128 → to_be_bytes`）：https://raw.githubusercontent.com/3Hren/msgpack-rust/master/rmp-serde/src/encode.rs

**C++**
- nlohmann `object_t`（key 字典序）：https://json.nlohmann.me/api/basic_json/object_t/index.md
- nlohmann `number_float_t`（NaN→null）：https://json.nlohmann.me/api/basic_json/number_float_t/index.md
- nlohmann Number Handling（u64 超界→double）：https://json.nlohmann.me/features/types/number_handling/index.md
- nlohmann `dump`（binary 的 JSON 形态）：https://json.nlohmann.me/api/basic_json/dump/index.md
- nlohmann `binary_t`（默认 json 仍把 `vector<uint8_t>` 当数组）：https://json.nlohmann.me/api/basic_json/binary_t/index.md
- msgpack-c 官方 wiki《adaptors》（MSGPACK_DEFINE array/map、MSGPACK_ADD_ENUM、vector<uint8_t>→bin）：https://raw.githubusercontent.com/wiki/msgpack/msgpack-c/v2_0_cpp_adaptor.md

**Go**
- `encoding/json` 官方文档（Marshal/Unmarshal 规则、[]byte base64、NaN/Inf 错误、未知字段说明）：https://pkg.go.dev/encoding/json
- Go 源码 `decode.go`（未知 key 默认忽略、null 语义）：https://raw.githubusercontent.com/golang/go/go1.24.4/src/encoding/json/decode.go
- `vmihailenco/msgpack/v5` 官方文档/README（默认 map、as_array、UseArrayEncodedStructs、UseCompactInts、omitempty）：https://pkg.go.dev/github.com/vmihailenco/msgpack/v5
- vmihailenco 源码 `encode_number.go`（`EncodeInt64` 定宽 / `EncodeInt` 变宽）：https://raw.githubusercontent.com/vmihailenco/msgpack/v5.4.1/encode_number.go
- vmihailenco 源码 `encode.go`（`[]byte`→`EncodeBytes`、`UseCompactInts` 注释）：https://raw.githubusercontent.com/vmihailenco/msgpack/v5.4.1/encode.go

**C#**
- STJ 自定义转换器官方文档（null 处理、enum 转换器）：https://learn.microsoft.com/en-us/dotnet/standard/serialization/system-text-json/converters-how-to
- STJ `UseStringEnumConverter`（「instead of numeric serialization」反证默认数字）：https://learn.microsoft.com/en-us/dotnet/api/system.text.json.serialization.jsonsourcegenerationoptionsattribute.usestringenumconverter
- Newtonsoft `NullValueHandling` 默认 Include（官方文档）：https://www.newtonsoft.com/json/help/html/P_Newtonsoft_Json_JsonSerializerSettings_NullValueHandling.htm
- MessagePack-CSharp 官方 README（v3/v4：`[Key(int)]` array、`KeyAsPropertyName`、Contractless、enum 默认整数、byte[]、timestamp ext、最紧凑 writer、wire v3↔v4 不变）：https://github.com/MessagePack-CSharp/MessagePack-CSharp#object-serialization （镜像：https://cdn.jsdelivr.net/gh/messagepack-csharp/messagepack-csharp@master/README.md）
- STJ `byte[]`→base64 的官方 issue（不计划支持数字数组）：https://github.com/dotnet/runtime/issues/30456

**Java**
- Jackson `DeserializationFeature` 源码（`FAIL_ON_UNKNOWN_PROPERTIES(true)`、`FAIL_ON_READING_DUP_TREE_KEY(false)`、enum 读取默认 name）：https://raw.githubusercontent.com/FasterXML/jackson-databind/2.17/src/main/java/com/fasterxml/jackson/databind/DeserializationFeature.java
- Jackson `SerializationFeature` 源码（`WRITE_ENUMS_USING_INDEX(false)`、`WRITE_ENUMS_USING_TO_STRING(false)`、`ORDER_MAP_ENTRIES_BY_KEYS(false)`）：https://raw.githubusercontent.com/FasterXML/jackson-databind/2.17/src/main/java/com/fasterxml/jackson/databind/SerializationFeature.java
- Jackson `ByteArraySerializer` 源码（byte[]→base64）：https://raw.githubusercontent.com/FasterXML/jackson-databind/2.17/src/main/java/com/fasterxml/jackson/databind/ser/std/ByteArraySerializer.java
- msgpack-java `MessagePack` 源码/文档（Packer/Unpacker 原语、无对象映射）：https://raw.githubusercontent.com/msgpack/msgpack-java/main/msgpack-core/src/main/java/org/msgpack/core/MessagePack.java
- Jackson msgpack dataformat（资料待核对）：https://github.com/msgpack/msgpack-java
- Jackson 3 属性排序默认变化（社区报告，待官方确认）：https://blog.csdn.net/m0_74070787/article/details/170564956

**TypeScript / JS**
- MDN `JSON.stringify`（NaN/Infinity→null、BigInt 抛 TypeError）：https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/JSON/stringify
- MDN `Number`（IEEE754 double / 安全整数 2^53）：https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Number
- `@msgpack/msgpack` 官方 README/映射表（null/undefined→nil、int family 规则、bin、timestamp ext、EncoderOptions 默认值）：https://raw.githubusercontent.com/msgpack/msgpack-javascript/main/README.md

**规范**
- MessagePack spec（整数范围与「最小字节数」建议、timestamp ext=-1、map/array/bin 格式族、map key 任意对象）：https://raw.githubusercontent.com/msgpack/msgpack/master/spec.md
- RFC 8259（JSON 对象无序、数字/NaN 约束）：https://www.rfc-editor.org/rfc/rfc8259

---

## 8. 给 denco 使用者的最小建议

```rust
// 与「现代 JSON 库默认（None→null）」双向
let json_cfg = JsonFormatConfig::new(MessageConfig {
    order: OrderPolicy::Any,          // JSON 对象无序
    unknown: UnknownPolicy::Skip,     // 对端可能多字段（Jackson 例外：它更严）
    duplicate: DuplicatePolicy::Last, // Go/Jackson/JS 都是后值覆盖
    option_repr: OptionRepr::Null,
});

// 与 rmp-serde::to_vec / msgpack-cxx MSGPACK_DEFINE / C# [Key(int)] / Go as_array
let mp_array = MpFormatConfig::array_default().with_option_repr(OptionRepr::Null);

// 与 rmp-serde::to_vec_named / MSGPACK_DEFINE_MAP / Go 默认 / C# keyAsPropertyName / TS object
let mp_name = MpFormatConfig::map_name_default().with_option_repr(OptionRepr::Null);

// MapTag 只用于「双方约定 FNV tag 或显式 #[denco(tag=N)]」的场景
let mp_tag = MpFormatConfig::map_tag_default().with_option_repr(OptionRepr::Null);
```

**一句话结论**：denco 的 JSON 与 MP 配置空间足以覆盖「struct + 标量 + Vec + Option + 自由 map」这一子集的绝大多数跨语言默认行为（MP 三种布局要按对端选对，Array 必须 Null），但 **enum、JSON bytes、128 位、Date/ext、MapTag 这五类必须在协议层避开或写适配层**；具体字节级/边角行为以实测结果为准（见 §6.2 清单）。

---

## 9. 实测核对（2026-12-05，C++ / Go / C# / Java / TS）

> 本节由三个并行子智能体完成：① C++/Go 实测；② C#/Java/TS 实测；③ 独立复核
> `\uXXXX` 与 `Skip`/`First`/`Last`。实测工程与日志在
> `denco/.tmp/interop-lab/scratch-cpp-go/`、`denco/.tmp/interop-lab/scratch-csjv-ts/`
>（临时目录，未提交 denco 仓库）。结论以实际运行输出为准。

### 9.1 实测环境与产物

| 组 | 库 | 产物 |
| --- | --- | --- |
| C++/Go | msgpack-cxx 7.0、nlohmann/json 3.11、Go `encoding/json`、vmihailenco/msgpack v5.4.1 | `scratch-cpp-go/REPORT.md`（489 行）+ `results/logs/`（含 hex dump、`byte-compare.log`） |
| C#/Java/TS | System.Text.Json、Newtonsoft.Json 13、MessagePack-CSharp 3.1.12、Jackson 2.23、msgpack-core 0.9.12、`@msgpack/msgpack` 3.1.3 | `scratch-csjv-ts/REPORT.md`（379 行）+ `results/logs/`（含 `hex_compare.log`） |

### 9.2 实测确认的「可兼容」结论（字节级一致）

- **MessagePack 明显优于 JSON**：denco 的 `Array + Null` / `MapName + Null` 在
  「enum 改成整数字段、bytes 用 `Vec<u8>`(bin)、`Option` 用 `Null`」的简单模型上，
  与多个库默认输出做到**逐字节一致**：
  - C++ `msgpack-cxx`：`MSGPACK_DEFINE`（默认 array）↔ `array_default().with_option_repr(Null)`；
    `MSGPACK_DEFINE_MAP` ↔ `map_name_default().with_option_repr(Null)`（实测逐字节相等）。
  - C# MessagePack-CSharp 3.1.12：`[Key(int)]`（array）与 `[Key(string)]`/`keyAsPropertyName`/
    Contractless（map str key）分别对应 `Array` / `MapName` 布局（`OptionRepr::Null`）。
  - Java `msgpack-core`：手写 str-key map ↔ `MapName`；手写**固定宽度 u16 tag key** +
    `#[denco(tag = N)]` ↔ `MapTag`。
  - TS `@msgpack/msgpack`：对象默认编码为 map（str key）↔ `MapName`；`Uint8Array` ↔ bin；
    `u64` 需 `BigInt` + `useBigInt64: true` 才能逐字节对齐。
  - Go `vmihailenco/msgpack v5`：struct 默认 map（str key）但 key 是 **Go 导出字段名**
    且整数默认**固定宽度**；加小写 `msgpack` tag + `UseCompactInts(true)`
    （array 布局再加 `UseArrayEncodedStructs(true)`）后与 denco 逐字节一致。
- **JSON 语义层可互通**（非字节级）：Newtonsoft.Json、Jackson、TS `JSON.stringify`、
  nlohmann/json、Go `encoding/json` 的默认输出在「struct + 标量 + Vec + Option + map」
  子集下可与 denco 互解；nlohmann 的 key 顺序是字典序、Go 需要小写 `json` tag 与
  bytes 适配（`[]int`），「字节完全一致」只在同一 writer 下成立。
- **`OptionRepr::Null` 是唯一稳妥选择**：所有被实测语言默认都把 null/nil 写出来；
  denco 默认 `Absent` 在解码显式 null 时报 `InvalidSyntax` / `InvalidTag`。
  `Null` 配置同时接受「字段缺省」（Option 解码为 None）与显式 null。

### 9.3 对调研结论的修正（重要）

1. **`UnknownPolicy::Skip` / `DuplicatePolicy::{First,Last}` 已实现且可用**：
   调研表 §1 的「已实现」正确；但 C#/Java/TS 实测报告曾称「v1 只有 Error」——
   经 root 用临时探针复核（`{"id":7,"extra":...}` + Skip 解码成功；重复 `"id"`
   在 First 下取 7、Last 下取 9），该说法不成立，按本修正为准。
2. **`MpFormatConfig::array_default()` 的 `option_repr` 是 `Absent`**（调研 §0 第 4 点、
   §6.2 第 13 项）：实测确认是缺陷——Array 布局下 `Option::None` 被省略导致位置
   错位、denco 自己都无法回解；`array_default().with_option_repr(OptionRepr::Null)`
   正常。**已修复**（提交 `cd2e66f` 把默认值改为 `Null`，并补了 Array 布局
   Option 占位的回归测试）。
3. **`MapTag` 确认是 denco 私有布局**（用户已认可该宣称）：没有任何库默认产生
   `0xcd/0xce` 固定宽度 FNV tag key；只有「对端手写固定宽度整数 key map」+
   `#[denco(tag = N)]` 才可行。C# `[Key(int)]` 是 array 索引，不能读 MapTag map。
4. **128 位整数**：rmp-serde 的 `u128/i128` 正好是 `bin8(16)` 大端，与 denco 完全一致；
   其余语言无原生 128 位（C++ 超 u64 会静默变 double 丢精度），需适配层。

### 9.4 实测发现的新缺陷（均已于 2026-12-05 修复）

1. **JSON 解码不支持 `\uXXXX`（以及 `\r`/`\b`/`\f`）转义** → **已修复**（提交 `96e4e70`）：
   `format_.rs` 的 Escape 分支补齐 `\r \b \f \/ \uXXXX`（含代理对），流式安全；
   编码侧同步补 `\r\b\f` 短转义，非法 hex/孤立代理项复用 `InvalidSyntax`。
   System.Text.Json 默认输出（中文/emoji/控制字符全部 `\uXXXX`）现可被 denco 解码，
   且新增了 STJ 风格的条件回归测试。
2. **JSON 流式窗口丢失字符串末尾转义** → **已修复**（提交 `e03ac00`）：
   `en/str_.rs` 在进入 `Close` 前先冲刷 format-layer 的 pending 转义；原 `#[ignore]`
   缺陷测试改为「整块与 1 字节窗口字节一致」的常规回归。
3. **`array_default()` 默认 `OptionRepr` 与文档矛盾** → **已修复**（提交 `cd2e66f`）：
   `array_message_config_()` 改为 `Null`，并补 Array 布局 `Option` 占位（nil）回归。

### 9.5 各语言「默认行为 → 推荐 denco 配置」实测速查

| 对端默认 | 推荐 denco 配置 | 备注 |
| --- | --- | --- |
| C++ msgpack-cxx `MSGPACK_DEFINE` / C# MCS `[Key(int)]` / Go `UseArrayEncodedStructs` / rmp `to_vec` | `MpFormatConfig::array_default()`（默认即 `Null`） | 字段顺序=声明顺序；enum→整数域、bytes→bin |
| C++ `MSGPACK_DEFINE_MAP` / C# `[Key(string)]`/Contractless / Go 默认（加小写 tag）/ Java 手写 str-key / TS object / rmp `to_vec_named` | `map_name_default().with_option_repr(OptionRepr::Null)` | 字段名需一致（Go 需小写 `msgpack` tag） |
| 需 MapTag | `map_tag_default().with_option_repr(OptionRepr::Null)` + 每字段 `#[denco(tag = N)]` | 对端必须手写固定宽度整数 key map；无默认库支持 |
| 跨语言 enum（无 MP Tag） | `.with_enum_repr(MpEnumRepr::external_name())`（rmp H，零配置）；`array_compat()`/`map_name_compat()`（NameArray）；`.with_enum_repr(MpEnumRepr::index_min())` + `#[denco(tag = N)]` | rmp-serde 四形态逐字节双向；其它语言手写「array 首元素/map key = variant 名或索引」分派；`MpEnumRepr::auto()` 可解码混合输入；细节见 `2026-12-05-mp-enum-orthogonal.md` |
| Newtonsoft / Jackson / TS / nlohmann / Go JSON | `JsonFormatConfig::new(MessageConfig { order: Any, unknown: Error|Skip, duplicate: Error|Last, option_repr: Null })` | enum/bytes/128 位需适配；Jackson 未知字段默认报错 |
| System.Text.Json 默认 | 与其它 JSON 库相同配置（`option_repr: Null`） | **已可直接兼容**（`96e4e70` 修复 `\uXXXX`/代理对/`\r\b\f` 解码）；STJ 属性名大小写敏感、enum/bytes 仍需适配 |

### 9.6 仍待实测 / 不在本轮范围

- `jackson-dataformat-msgpack` 的 POJO 默认映射（本机未安装）；MessagePack-CSharp 4.x；
  denco 对 `\b/\f/\r`、孤立代理项、非法 UTF-8 的逐项行为；MP unknown/duplicate key
  的逐项容忍度；RapidJSON、Go `omitempty`/自定义 tag、自由 map 的更多组合；
- Date/time/ext、自由 map key 类型、错误路径与截断输入（不属于「简单系统」默认兼容
  范围，协议层建议避开或写适配层）。
