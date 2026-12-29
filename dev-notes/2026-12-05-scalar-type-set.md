# P1 标量类型集合与各格式 wire 映射

> **当前结论**：P1 为每个 Rust 标量类型提供一个 `TokenKind` / `ValueRef` 变体
> （`u8`..`u128`、`i8`..`i128`、`f32`/`f64`、`bool`、`char`、`()`，保留既有
> `String`/`Bytes`）；token 层叶子 codec **直接产出目标类型并做范围检查**，
> parser 按 schema kind 精确匹配、零转换。`u128`/`i128` 在 MP 用 `bin(16)`
> 大端（`i128` 补码），JSON 用十进制；`char` = 1 个 Unicode 标量的字符串；
> `()` = MP nil / JSON `null`。

## 1. 范围

P1 覆盖的 Rust 标量：

- 无符号整数：`u8`、`u16`、`u32`、`u64`（已有）、`u128`；
- 有符号整数：`i8`、`i16`、`i32`、`i64`、`i128`；
- 浮点：`f32`、`f64`；
- `bool`、`char`、`()`；
- 保留既有 `String` / `Bytes`（`Vec<u8>` 走 Bytes 的既有约定：JSON 数字数组、
  MP bin）。

与既有类型的关系：

- `Vec<T>`（元素为上述 leaf）继续用 `NeedElemOrEnd { kind, allow_null }`，
  `allow_null` 支持 `Vec<Option<leaf>>`；**非 leaf 元素**（`Vec<用户类型>` /
  `Vec<Vec<T>>`）仍属 P2 的 `ElemKind` 扩展，不在 P1。
- `Option<T>`（leaf）`None` 仍用 `Value { kind: T 的 TokenKind, value:
  ValueRef::Null }`；容器型 `Option<struct>`/`Option<seq>` 继续用
  `TokenEvent::Null` + `NeedStructBeginOrNull`/`NeedSeqBeginOrNull`，本阶段不变。
- `()`（unit）与 enum unit variant 的 nil payload 都用 `TokenKind::Unit` +
  `ValueRef::Null`。
- 字段 key / tag / `TAG_WIDTH` 不属于标量集合：key 仍是 `u16`/`u32` 固定宽度
  或字符串，不随 P1 改变。

不包含：

- 通用容器（`Vec<T>` 非 leaf 元素、`Option<容器>` 之外的 map/seq 形态）、
  allocator / arena / 借用输出 / 零拷贝（P2/P3）；
- `NumberRepr` 等可配置数字表示（见 §6，暂不做）；
- 时间/日期/Decimal 等非原生标量（可用 newtype + 既有 String/Bytes 表达）。

## 2. 原语形状（封闭枚举，breaking 已接受）

P1 完成后：

```rust
pub enum TokenKind {
    U8, U16, U32, U64, U128,
    I8, I16, I32, I64, I128,
    F32, F64,
    Bool, Char, Unit,
    String, Bytes,
}

pub enum ValueRef<'k> {
    U8(u8), U16(u16), U32(u32), U64(u64), U128(u128),
    I8(i8), I16(i16), I32(i32), I64(i64), I128(i128),
    F32(f32), F64(f64),
    Bool(bool), Char(char),
    String(&'k str), Bytes(&'k [u8]), Null,
}
```

说明：

- **每 Rust 类型一个变体**，不做「整数统一 `I64`/`U64` + parser 转换」：parser
  按 schema 的 `TokenKind` 精确匹配 `(kind, value)`，无需转换/溢出处理扩散到
  parser；derive 生成物直接映射 Rust 类型。
- `TokenKind` 可继续 `Copy + Eq`（浮点是独立 unit 变体）；`ValueRef` 因含
  `f32`/`f64`，derive 需从 `Clone, Copy, Debug, PartialEq, Eq` 改为
  `Clone, Copy, Debug, PartialEq`（**移除 `Eq` 是 breaking 的 trait impl 变化**，
  0.x 接受）。
- 新增变体是 breaking（所有穷尽 `match` 需补分支）；`Value{kind,Null}` 仍表示
  leaf `Option<T>` 的显式 null（`kind` 携带 `T` 的类型信息），容器型 Option 的
  `TokenEvent::Null` 不受影响。
- `String`/`Bytes` 语义不变；JSON 的 bytes 仍是数字数组、MP 的 bytes 仍是 bin。

## 3. wire 映射表

约定：MP「最小表示」指编码时选能表示该值的最小 uint/int 编码；「解码接受」
指 token 层接受哪些 tag/形态，再按目标类型做范围检查。

| Rust 类型 | MP（MessagePack） | JSON |
|---|---|---|
| `u8` | uint：positive fixint `0x00–0x7f`；`uint8 0xcc`；**解码**：接受 fixint/uint8/16/32/64，范围检查到 u8 | 十进制整数（0..=255）；范围检查 |
| `u16` | 同上，最小表示 fixint/uint8/uint16；解码接受 fixint/uint8/16/32/64 后范围检查 | 十进制整数 |
| `u32` | 最小表示 fixint/uint8/uint16/uint32；解码接受 fixint/uint8/16/32/64 后范围检查 | 十进制整数 |
| `u64` | 现状：fixint/uint8/16/32/64；解码接受 fixint + `0xcc–0xcf` | 十进制整数（现状） |
| `u128` | **bin8(16) 大端**：`0xc4 0x10 <16B>`（解码接受 bin8/16/32 中长度恰为 16 的大端字节；其它长度 → `InvalidTag`） | 十进制 u128（无符号、无负号；溢出 → `NumberOverflow`） |
| `i8` | int：positive/negative fixint、`int8 0xd0`；**解码**：接受 fixint + `int8/16/32/64`（可选接受 uint tag，见 §6），范围检查到 i8 | 十进制整数（可带 `-`）；范围检查 |
| `i16` | 最小表示 fixint/int8/int16；解码接受 fixint + int8/16/32/64 后范围检查 | 十进制整数 |
| `i32` | 最小表示 fixint/int8/int16/int32；解码接受 fixint + int8/16/32/64 后范围检查 | 十进制整数 |
| `i64` | 最小表示 fixint/int8/int16/int32/int64；解码接受 fixint + int8/16/32/64 | 十进制整数 |
| `i128` | **bin8(16) 二进制补码大端**：`0xc4 0x10 <16B two's complement>` | 十进制 i128（可带 `-`；溢出 → `NumberOverflow`） |
| `f32` | `float32 0xca` + 4B 大端 IEEE-754；**全 bit pattern 支持**（含 NaN/±Inf/subnormal） | 数字（整数/小数/指数）；仅有限值；编码 NaN/±Inf → `UnsupportedFloat`；解码溢出 → `OutOfRange` |
| `f64` | `float64 0xcb` + 8B 大端；全 bit pattern 支持 | 同 f32 |
| `bool` | `0xc3`=true / `0xc2`=false；其它 tag 视为 `InvalidTag` | `true` / `false` 字面量；其它 token 是 `InvalidSyntax` |
| `char` | MP `str`（fixstr/str8/16/32）：内容必须**恰好 1 个 Unicode 标量**（1–4 字节 UTF-8）；否则 `InvalidChar`；非法 UTF-8 沿用 `InvalidUtf8` | JSON 字符串：恰好 1 个 Unicode 标量；否则 `InvalidChar` |
| `()` | `nil 0xc0` | `null` |
| `String` | MP str（现状） | JSON 字符串（反斜杠/控制字符按现有 codec） |
| `Bytes` | MP bin（现状） | JSON 数字数组（现状） |

补充：

- **数字最小表示只在编码侧**；解码必须接受同类更宽 tag 再范围检查（JSON 与
  MP 均如此），避免同 schema 在不同实现间因整数宽度选择而失败。
- MP `u128`/`i128` 使用 bin 的**长度前缀**（bin8 len=0x10）；选择 bin8 而不是
  fixext/ext 是因为语义是「字节串」而非扩展类型。解码侧对 bin8/16/32 只要总长
  16 即接受（兼容其它实现用 bin16/32 头）。
- JSON 数字语法按 JSON 规范（不允许前导零、`+`、十六进制）；`-0` 对无符号目标
  建议按 0 接受（见 §6）。
- `char` 的 MP 编码与 `String` 共用 str codec，只在**解码完成后**做标量数量
  校验；编码 `char` 天然是 1 个标量，直接按 str 写。
- `()` 的 MP/JSON 实现可复用现有产品机 Unit 路径（nil/null），不新增编码动作。
- **f32 的 JSON 文本策略（已定）**：编码用 `f32` Display（shortest round-trip），
  解码 `parse::<f32>()`；不经过 f64 文本中转。
- **JSON `-0` 对无符号目标**：按 0 接受（已定默认）。
- **`Vec<u8>` 映射**：P1 继续映射 `TokenKind::Bytes`（JSON 数字数组 / MP bin）；
  如 derive 阶段需要 `Vec<u8>` 走 seq，用属性显式选择。

## 4. 错误与范围检查

原则：**解码范围/形态错误由 token 层叶子 codec 报**；错误偏移沿用既有契约
（token 错误相对 rebase；`TrMessageError` 语义错误绝对定位）。

建议的 error kind（名字可在实现时微调）：

- MP `MpDecodeKind` 新增：
  - `OutOfRange`：数值能解析但不落在目标 Rust 类型范围（如 u8 目标收到
    0x012c=300；i16 目标收到 int32 值；f32 目标收到超出 f32 的有限 f64）；
  - `InvalidChar`：str 形态合法但不是恰好一个 Unicode 标量；
  - 其余沿用：非法 marker/宽度 → `InvalidTag`；非法 UTF-8 → `InvalidUtf8`；
    截断 → `UnexpectedEof`。
- MP `MpEncodeKind`：P1 编码侧**不需要新增**（Rust 类型值天然在范围内；char
  天然合法；u128/i128 bin16 固定 16 字节）。若实现选择对「u8 用非最小表示」做
  校验也不应新增错误（编码器自己决定最小表示）。
- JSON `JsonDecodeKind` 新增：
  - `OutOfRange`：目标窄类型范围错误（u8<-300、f32<-1e300 等）；
  - `InvalidChar`：字符串不是恰好一个 Unicode 标量；
  - 既有 `NumberOverflow` 保留给**文本本身超出该格式最大整数载体**（u128/i128
    十进制文本超出 128 位、u64 文本超 64 位等），与 `OutOfRange`（值可解析但
    装不进目标类型）区分；
  - 非数字/非法字面量 → `InvalidSyntax`（JSON 既有）；浮点解析溢出到 Inf →
    `OutOfRange`。
- JSON `JsonEncodeKind` 新增：
  - `UnsupportedFloat`：编码 NaN/±Inf（JSON 无此字面量）；
  - `InvalidString`（既有）继续用于控制字符；char 编码不会失败（Rust `char`
    必为标量）。

错误语义建议：`OutOfRange` 的 `read/sum` 指「已完成解析的数字/字节串末尾」，
便于驱动定位；`InvalidChar` 指字符串 token 结束处（错误位置在完成解码之后）。

## 5. 实现清单（已落地）

实际提交（每阶段保持 workspace 可编译、测试全绿）：

1. **原语扩展**（`2c43a70`）：`TokenKind`/`ValueRef` 加变体；`ValueRef` 去 `Eq`；更新
   `abs_denco` 内所有穷尽 match/文档/doctest；本阶段生产代码用
   `todo!` 之外的方式保持编译（例如新增 match 分支返回现有
   `UnexpectedToken`/`InvalidTag` 或显式 `unimplemented` 路径要避免 panic，
   建议先只加变体与 match 分支，codec 未实现时返回已有的 `InvalidTag`/
   `InvalidSyntax`，测试暂不覆盖）。
2. **MP 叶子 codec**（`b4ad587`，私有 `crates/mp_denco/src/message/leaf_.rs`）：
   - unsigned：`u8/u16/u32` 复用现有 `U64Decoder` 的扫描逻辑 + 目标范围检查；
     编码侧做最小表示；
   - signed：新增 `I8/I16/I32/I64` codec（fixint + int tag 解析，范围检查；
     编码最小 int 表示）；
   - `u128`/`i128`：新增 bin16 codec（encode bin8(16)；decode bin8/16/32 长度
     16，i128 补码转换）；
   - `f32`（0xca）/`f64`（0xcb）；`bool`（c2/c3）；`char`（str decoder + 标量
     校验）；`unit`（nil，可复用现有产品机路径）。
3. **JSON 叶子 codec**（`5a93a6b`，私有 `crates/json_denco/src/message/leaf_.rs`）：
   - 整数解析泛化为「符号 + 十进制幅度」：幅度先按 `u128` 累积并检查
     `NumberOverflow`，再按目标类型（u8..u64/u128/i8..i128）做范围检查；
     `i128::MIN` 的幅度 2^127 需单独处理（幅度恰好 2^127 只允许 i128 负号）。
   - 浮点：复用数字扫描（含小数/指数），收集数字文本后 `core::str::FromStr`
     解析 `f64`/`f32`（core 的 float FromStr 在 no_std 可用）；非有限/溢出 →
     `OutOfRange`。
   - `bool` 字面量（跨 feed 匹配，类似现有 `null` matcher）；`char` 用
     `StrDecoder` + 标量校验；`()` 复用 null 路径。
4. **产品机 leaf 分派 + 测试**（随 2/3）：MP/JSON 的 `NeedValue{kind}` /
   `NeedElemOrEnd{kind}` 的 `LeafDecoder::new_for_`、`LeafEncoder::new_`、
   `LeafDecoder`/`LeafEncoder` 内部 feed/match 扩展；补齐 1 字节 sync/async、
   范围错误、char/bool/float 边界测试。
5. **derive 映射**（`9cd0ccf` 起）：Rust 类型 → `TokenKind`/`ValueRef`；
   `Vec<u8>` 继续映射 `Bytes`（JSON 数字数组），其它 `Vec<T>` 走 seq；
   `Option<T>` leaf 走 `Value{kind,Null}`。
6. **文档/迁移**：本文档已补 §8；`2026-12-05-message-layer-public-api.md` §3
   原语清单与 `2026-12-04-v0.2-design.md` P1 段已同步；`ValueRef` 去 `Eq`
   的 breaking 说明见 §2 与 §8。

## 6. 未决 / 风险

1. **f32 的 JSON 十进制策略（已定）**：采用方案 A——编码用 `f32` 的 Display
   （Rust 保证 shortest round-trip），解码直接 `parse::<f32>()`（core 实现正确
   舍入，支持 full range/subnormal）；不走 f64 文本中转。
2. **signed int 解码是否接受 uint tag（已定）**：接受。MP 的 `i8..i64` 目标
   接受 positive fixint / uint tag（值在范围内即可），也接受 fixint/int tag；
   与多数实现及 JSON 行为一致，不加严格模式配置。
   3. **u128/i128 bin16 互操作**：其它语言实现可能用不同扩展类型表达 128 位整数；
   P1 只定义本 crate 的互操作基线（bin16 大端 / 补码），不承诺与任意第三方
   扩展兼容。
4. **JSON 大整数/浮点精度**：整数走精确 u128/i128 解析；浮点按 IEEE-754
   解析，`0.1` 等十进制到二进制存在固有舍入；如需十进制精确表示需
   Decimal 类型（P1 不含）。
5. **`NumberRepr` 配置**：如「整数是否优先最小表示」「浮点是否强制小数格式」
   暂不做；P1 固定上述 wire 规则。
6. **`Option<u128>` 等组合**：leaf null 事件不变（`Value{kind:U128, value:Null}`）；
   容器型 Option 的 `TokenEvent::Null` 也不变；无需额外设计。
7. **unit 的编码动作**：复用 `WriteValue{kind: Unit, value: Null}`；是否允许
   `()` 作为字段/元素（是）与 enum unit variant payload（是）保持不变。
8. **char 作为 key / tag**：不支持（key 仍是固定宽度 uint 或字符串），P1 不改。
9. **`Vec<u8>` 歧义**：Rust `Vec<u8>` 映射 `Bytes`（JSON 数字数组）还是
   `Vec<U8>` seq？P1 保持既有约定映射 `Bytes`；derive 阶段如需区分可加属性。

## 7. 兼容性影响（实现时的 breaking 点）

- `TokenKind` 新增 13 个变体、`ValueRef` 新增 13 个变体：所有**穷尽 match**
  必须补分支。生产代码现有 4 个叶子分派点会 breaking：
  - `crates/mp_denco/src/message/decode_.rs::LeafDecoder::new_for_`（按 kind 分派）；
  - `crates/mp_denco/src/message/encode_.rs::LeafEncoder::new_`（按 `ValueRef` 分派）；
  - `crates/json_denco/src/message/decode_.rs::LeafDecoder::new_for_`；
  - `crates/json_denco/src/message/encode_.rs::LeafEncoder::new_`；
  以及两者的 `LeafDecoder`/`LeafEncoder` 枚举变体与 `feed_` match。
- `ValueRef` 去 `Eq`：任何对 `ValueRef` 使用 `Eq` 约束/派生 `Eq` 的代码会
  breaking（仓库内目前无此类用法；测试主要用模式匹配）。
- `TokenKind`/`ValueRef` 引用点较多（当前 `TokenKind::` 约 237 处、
  `ValueRef::` 约 123 处），其中多数是模式匹配且已带 `_` 兜底，但 derive
  生成物和测试里的穷尽 match 需逐一检查。
- `NeedValue{kind}`/`NeedElemOrEnd{kind}` 的**形状不变**（只扩展 kind 取值），
  产品机分派逻辑需要新增分支；`allow_null`/容器 OrNull 语义不变。
- 文档：`2026-12-05-message-layer-public-api.md` §3 的 `TokenKind`/`ValueRef`
  代码块、`2026-12-04-v0.2-design.md` 的 P1 段与 §2.7 清单需同步（已加交叉
  引用，细节在实现阶段更新）。

## 8. 实现落点与最终取舍（2026-12-05 实现后回填）

实现落点：

- 原语：`crates/abs_denco/src/message/primitives_.rs`；`TokenKind` 新增 13 个变体，
  `ValueRef` 对应新增 13 个载荷变体并移除 `Eq`（`TokenEvent`/`EncodeAction`
  同步降为 `PartialEq`）。
- leaf codec 放在**各 format crate 的 message 层私有模块**（`crates/mp_denco/src/
  message/leaf_.rs`、`crates/json_denco/src/message/leaf_.rs`），不扩展旧
  `de`/`en` 公共 codec 面；产品机的 `LeafDecoder`/`LeafEncoder` 只做分派。
- 新增公开错误 kind：`MpDecodeKind::{OutOfRange, InvalidChar}`、
  `JsonDecodeKind::{OutOfRange, InvalidChar}`、`JsonEncodeKind::
  UnsupportedFloat`；MP 编码侧不新增 kind。

实现中定稿的细节（原设计未写死的部分）：

1. **MP 有符号编码只使用 signed 形态**：`i16 = 200` 编码为 `int16`（3 字节）
   而不是更短的 `uint8`（2 字节）。理由：与 §3 wire 表「最小表示 fixint/int8/
   int16」一致，解码侧已同时接受 uint tag；跨实现字节最短化需要格式配置
   （`NumberRepr`，P1 不做）。解码仍接受 fixint + uint8..64 + int8..64。
2. **浮点接受矩阵**：解码时 `f32` 目标接受 `0xca`（float32）与 `0xcb`
   （float64，有限值超出 f32 范围报 `OutOfRange`，NaN/Inf/次正规保留）；
   `f64` 目标也接受两种 tag。编码固定 `f32→0xca`、`f64→0xcb`。理由：§4
   「f32 目标收到超出 f32 的有限 f64」说明跨宽度解码必须支持。
3. **MP `bin(16)` 形态**：编码写 `bin8` 头 `0xc4 0x10` + 16 字节；解码接受
   `bin8/16/32` 但总长度必须恰为 16，否则 `InvalidTag`（定位在长度头结束处，
   因为必须读完长度才能判定）。
4. **JSON 整数语法严格化**：message 层拒绝前导零/`+`/十六进制；整数目标遇到
   `.`/`e`/`E` 报 `InvalidSyntax`；无符号目标 `-0` 按 0 接受、负非零
   `OutOfRange`；有符号目标允许负幅度 `MAX+1`（`iN::MIN`），`i128` 的
   `2^127` 正幅度 `OutOfRange`。`NumberOverflow` 只表示文本幅度超出 `u128`。
   旧 `de::U64Decoder`（v0.1 用户层）行为不变，严格语法只作用于 message 层。
5. **JSON 数字 token 的结束依赖边界字节**：`TrDecodeMachine` 没有 EOF 信号，
   数字必须看到非数字字节（空白/`,`/`]`/`}`）才能收尾；顶层裸数字由驱动补
   空白。该限制与 §6/主设计「EOF 归属」未决项一致，P4 驱动收尾 API 时处理。
6. **char 的 JSON 编码 vs 解码不对称**：编码对 `"`/`\`/`\n`/`\t` 用短转义、
   其它 `<0x20` 控制字符写 `\u00XX`（保证编码不失败）；解码 `\uXXXX` 属 P4，
   当前仍报既有 `UnsupportedEscape`。因此测试的 char 往返样本不含控制字符。
7. **`Vec<Option<()>>` 不支持**：`Unit` 按 P1 约定不进 leaf codec（产品机单独
   处理 nil），`Vec<Option<()>>` 的非 nil 元素会得到 `UnexpectedToken`；
   `Vec<Option<leaf>>` 的其它 leaf 正常。
8. **错误定位**：`OutOfRange`/`InvalidChar` 定位在 token 完成处（§4 语义）；
   `InvalidTag` 定位在非法 marker 本身；截断仍由驱动合成 `UnexpectedEof`。

## 9. 与 derive 的衔接

derive 的 Rust 类型 → `TokenKind` 映射直接使用本表：`u8`..`u128`/`i8`..`i128`/
`f32`/`f64`/`bool`/`char`/`()`/`String`/`Vec<u8>` 各对应一个 kind；
`Vec<u8>` 固定映射 `Bytes`（JSON 数字数组、MP bin），其它 `Vec<leaf>` 走
`NeedElemOrEnd`；`Option<leaf>` 走 `Value{kind,Null}`。端到端覆盖见
`crates/denco_macro/tests/derive_sansio_.rs::derive_scalar_field_mapping_`。
