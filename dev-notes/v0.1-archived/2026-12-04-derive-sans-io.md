# 格式无关 derive：双层状态机

> **2026-12-04 第二轮修订**：本文旧版（单层 Packer/Reformer + `TrEncodeCtx` 闭集）
> 已废弃。旧方案让派生结构体直接持有「字段类型 → 子 codec」的 GAT 投影，导致
> 约束被迫上移到 `TrEncodeCtx` 的 where 子句（E0276）；给 `StrEncoder` 加第二个
> `TrEncoder<T>` 又暴露了驱动器 `T` 推断问题（E0283），而薄包装只是掩盖症状。
> 新方案把状态机拆成「字节/token 层」和「复合 parser 层」，两者只通过语义原语
> 通信。旧方案不再作为当前结论；下面只保留其失败原因作为设计约束。

> **2026-12-04 第三轮修订**：字节级探针（`.tmp/derive_probe/byte_probe/`）
> 已验证同一产品机接真实同步/异步驱动（含 1 字节窗口、MP 式无 end tag 容器）。
> 据此确定：编码动作携带 `FieldRef`；`NeedFieldOrEnd` 同时接受 key/StructEnd，
> `NeedStructEnd` 保留但第一版不构造；Fixed = 声明顺序子序列；`TAG_WIDTH`
> 用 parser 关联 const；`allow_empty` 在容器结束时检查；count 默认值按格式区分。
> 详见 §2.6、§3.2、§4。

**结论（2026-12-04）**：

- 每个用户类型 × 每个方向（Encode / Decode）由宏生成一个**专属的复合状态机**
  （parser / generator）；它只处理语义原语，不碰字节，不知道 JSON/MP。
- 每个格式 crate 提供一个**字节/token 层**，负责字节窗口 ↔ 语义 token 的转换；
  它持有底层 `u64`/`str`/`bytes`/struct token 的 codec。
- 两层拼成一个**产品机**，产品机才是 driver 看到的 sans-io machine；同步/异步
  driver 只提供窗口，共用同一个产品机类型。
- `TrEncoder<T>` / `TrDecoder<T>` 只属于字节层的单值 codec；复合层不引用它们，
  因此基础类型可以自由实现多个 `TrEncoder<T>`。
- 结构体布局、字段存在性、字段数校验、字段名/tag 校验全部由**配置**决定；
  底层提供能力，是否使用由调用者配置选择。

---

## 1. 为什么旧方案不可行

旧方案生成的派生结构体形如：

```rust
struct __DencoEncodeSample<'v, C: TrEncodeCtx> {
    __field_0_: Option<<C as TrEncodeValue<u64, C::Error>>::Encoder<'v>>,
    __field_1_: Option<<C as TrEncodeValue<String<Global>, C::Error>>::Encoder<'v>>,
}
```

- `TrEncodable::Encoder<'v, C>` 是对所有 `C: TrEncodeCtx` 声明的关联类型；
- 结构体字段里的投影要求 `C: TrEncodeValue<FieldTy>`；
- impl 不能给关联类型加更严的约束（E0276），约束只能上移到 `TrEncodeCtx`；
- 给 `StrEncoder` 加 `TrEncoder<String>` 又让旧的通用 driver 推不出 `T`（E0283）。

根因不是编译器，而是**把字段子 codec 的类型放进了用户类型层的公共类型**。
新的双层模型把子 codec 完全留在字节层，复合层只持有字段槽和 parser 状态，因此
不会出现字段类型投影，也不需要闭集 where 子句。

## 2. 双层状态机

### 2.1 字节/token 层（格式相关）

职责：

- 解码：吃 `rx: &[u8]`，产出语义 token 事件；持有 token 的内部阶段（标签、
  长度、转义、数字累积、容器标点）。
- 编码：吃语义写出动作，产出 `tx: &mut [u8]`；持有 token 的写出进度。

它知道：

- 本格式的语法（JSON 引号/逗号/冒号/空白，MP tag/长度头/array/map/bin）；
- 本格式的 token 种类（u64 / str / bytes / struct begin/end / field key / …）；
- 本格式的运行时配置（array 还是 map、字段 key 用名字还是 tag、字段数策略、
  Option 表示为缺省还是 null、未知字段策略的语法部分）。

它不知道：

- 用户类型有哪些字段、字段顺序、字段是 required 还是 optional；
- 用户类型状态机的下一步期望（它从复合层的 action 得到）。

### 2.2 复合 parser 层（用户类型专属、格式无关）

解码 parser 是一个确定的状态机：

```text
δ_decode: State × TokenEvent -> (State, DecodeAction)
```

编码 generator 是对偶：

```text
δ_encode: State × TokenAck -> (State, EncodeAction)
```

它知道：

- 字段 schema：字段顺序、字段名/tag/alias、字段 kind、required/optional/
  skip/default；
- 当前已接受的字段集合、当前字段值槽、当前阶段；
- 运行时 message 配置（顺序、未知字段、重复字段、Option 表示等）。

它不知道：

- 任何字节、任何格式类型、任何底层 codec；
- 窗口大小、同步/异步、IO。

### 2.3 原语

第一版原语（结构体）：

```rust
pub enum TokenKind {
    U64,
    String,
    Bytes,
}

pub enum FieldKey<'k> {
    Name(&'k str), // 命名 map 的 key
    Tag(u32),      // 数字 tag map 的 key；值域按 TagWidth 为 u16/u32
    Index(usize),  // 位置/下标 key
}

pub enum ValueRef<'v> {
    U64(u64),
    String(&'v str),
    Bytes(&'v [u8]),
    Null,
}

pub enum TrMessageError {
    UnexpectedToken,
    WrongType,
    UnknownField,
    UnknownVariant,
    DuplicateField,
    OrderViolation,
    MissingField,
    CountMismatch,
}
```

要点：

- `FieldKey` 让同一个 parser 同时支持命名 map、数字 tag map、下标 map、位置
  array；token 层按 layout 产出/读取实际 key。
- tag 由宏在编译期按字段名计算，并放进 parser 的 schema；token 层只把 tag 当
  `u64` 读写，不需要共享 tag 函数。宏负责检查同一结构体内的 tag 碰撞。
- `StructBegin { count: Option<usize> }` 把「格式有没有长度头」显式化；parser
  可以在有 count 时做校验，没有时依赖 `StructEnd`。
- `SkipValue` 让「未知字段跳过」成为可选能力；MP 产品机已实现（token 层跳过
  一个完整值后回到 `NeedFieldOrEnd`），JSON 与 derive 生成物待接。
- 事件只携带 `ValueRef`（不携带 owned 值）：token 层借出输入 span 或写 sink，
  消息层在 `on_event` 内同步落槽并分配（allocator 来自 `DecoderCtx`）；
  `TokenEvent` 的生命周期不跨 feed。显式 null 用 `ValueRef::Null` 表示，
  `TokenKind` 不含 `Null`：事件里的 `kind` 取字段期望的 kind；只有
  `OptionRepr::Null` 时 token 层才产出/写出它。

### 2.4 产品机

产品机 = 字节层状态 + parser 状态 + 进度。

解码：

```text
feed(rx):
  loop {
    如果 token 层有 active token：推进它；
    token 完成 -> 产生 TokenEvent -> parser.on_event(event)? -> 得到 DecodeAction；
    action 决定 token 层下一步读什么；
    窗口耗尽 -> Progress { read, needed }；
    parser Done -> Success { read, sum }。
    错误：token 错误按 read rebase；parser 的 TrMessageError 由产品机带上绝对偏移。
  }
```

编码：

```text
feed(tx):
  loop {
    如果 token 层有 active token：推进它；
    token 完成 -> parser.ack(ack) -> 得到下一个 EncodeAction；
    action 创建下一个 token；
    窗口写满 -> Progress { written, needed }；
    parser Done -> Success { written, sum }。
    错误：token 错误按 written rebase。
  }
```

- 产品机是 driver 唯一接触的 machine；它的 `feed` 里没有 `async`/`.await`/IO。
- 同步/异步 driver 只负责窗口与提交 `read`/`written`；产品机类型完全相同。
- `total` 由产品机跨 `feed` 累计；token 层的 `read`/`written` 是本次窗口内偏移，
  错误 rebase 到绝对偏移。
- 产品机的 `needed`：由 token 层给出；parser 不参与。

### 2.5 同步/异步验收

验收标准：同一个产品机类型，用两个 driver 跑同一组数据，字节/输出完全一致。

```rust
// 同步
let mut machine = JsonMessageDecoder::<Sample>::new(config);
loop {
    let window = reader.fill_buf()?;
    let st = machine.feed(window)?;
    reader.consume(st.read_count());
    if st.total_consumed().is_some() { break; }
}

// 异步
let mut machine = JsonMessageDecoder::<Sample>::new(config);
loop {
    let window = reader.read_async(...).await?;
    let st = machine.feed(window)?;
    reader.commit(st.read_count());
    if st.total_consumed().is_some() { break; }
}
```

产品机不知道 `window` 从哪来；`feed` 是唯一推进入口。

### 2.6 字节级探针结论

`.tmp/derive_probe/byte_probe/` 用玩具格式（name/tag key、u64/str/bytes/null、
可选 end tag）验证：

- 同一个 `ToyDecodeMachine<'a, P>` / `ToyEncodeMachine<'a, 'v, G>` 实现真实
  `TrDecodeMachine` / `TrEncodeMachine`，同步 `BufReader(1)` 与异步
  `abs_buff` 驱动在 1 字节窗口下字节/输出完全一致。
- Array + NullPlaceholder、MapName、MapTag u16/u32、count
  Exact/Range/Ignore、allow_empty、Fixed/Any、未知/重复字段、显式 null 均通过。
- MP 式「有 count、无 end tag」容器通过：token 层用 count 判定 entry 用尽并
  合成 `StructEnd`。

由此固定的实现约束：

1. `NeedFieldOrEnd` 必须允许 `StructEnd`；token 层按首字节派发 key/end。只按 layout
   固定读 name/tag 会让空 map 失败。
2. 位置容器（Array / MP array）的 count 是结构长度，token 层靠它决定何时结束；
   `Ignore` 只跳过数值校验，不改变长度语义。MP map 的 count 同样是长度；
   JSON 的 `StructBegin { count: None }` 走 end tag。
3. 错误偏移：token 层错误用 `rebase_(feed 内前缀, total + 前缀)`；parser/语义
   错误直接用本次 feed 已消费量构造，不能再 rebase 一次（否则 1 字节窗口下
   `read` 会超过窗口）。
4. 产品机的 `total` 必须在**所有** Progress 返回路径上累加，包括格式框架自己
   读 `{`/`,`/`:`/`}` 的 Progress；只累加 active token 的 Progress 会让后续
   parser/token 错误偏移少算。JSON 探针用 1 字节窗口暴露过这个 off-by-one。
5. 现有叶子 codec 可以直接当 token codec：token 层持有 `U64Decoder` /
   `StrDecoder` / `BytesDecoder` 对象，每次 feed 调其 `machine()`，成功后
   `try_into_output` 取 owned 输出；JSON 探针已验证（字段名也用 `StrDecoder`）。

## 3. 生成算法

### 3.1 输入

宏拿到：

- 结构体字段列表：`(index, ident, ty, attrs)`；
- 字段名（可被 `#[denco(rename = ...)]` 覆盖）；
- 别名列表（`#[denco(alias = ...)]`）；
- tag（默认 FNV-1a 32，按类型级 `TagWidth` 截断到 u16/u32，可被
  `#[denco(tag = ...)]` 覆盖）；
- presence：`Required` / `Optional`（`Option<T>`、`#[denco(default)]`）/
  `Skipped`（`#[denco(skip)]`）；
- kind：`u64` / `String` / `Vec<u8>` / 后续的其它 token kind；
- 类型级 `TagWidth`（`u16` / `u32`，默认 `u32`），决定 tag 值域与碰撞检查；
- 运行时 `MessageConfig`（layout / count / allow_empty / option_repr / order /
  unknown / duplicate / positional_holes）。

### 3.2 解码 parser 的生成

状态（第一版通用 seen-set 算法）：

```rust
enum State {
    Start,
    Fields,                 // 已接受 StructBegin，等待 field key 或 StructEnd
    Value { field: usize }, // 已接受 field key，等待值
    Done,
}

struct Parser {
    state: State,
    seen: [bool; N],        // 或 u64 位图（N <= 64）
    slots: Slots,           // 每字段一个槽
    config: MessageConfig,
}
```

槽类型：

- `Required T`：`Option<T>`；`StructEnd` 时仍为 `None` → 缺字段错误。
- `Optional Option<T>`（`Absent`）：`Option<Option<T>>`；缺省 → `None`，
  值 → `Some(Some(v))`，显式 null → `Some(None)`（若启用 `Null`）。
- `#[denco(default)] T`：`Option<T>`；缺省 → `Some(T::default())`。
- `Skipped`：直接 `T::default()`，不参与 seen 检查。

转移：

```text
Start + StructBegin { count } -> Fields
    动作：NeedFieldOrEnd
Fields + FieldKey(k) ->
    用 k 匹配 schema：name/alias/tag/index；
    未知字段：按 config.unknown 决定 Fail 或 SkipValue；
    重复字段：按 config.duplicate 决定 Fail 或覆盖/忽略；
    顺序：config.order == Fixed 时校验 k 是否保持声明顺序（见下）；
    动作：NeedValue { kind: field.kind }，state = Value { field }
Value { field } + Value { kind, value } ->
    校验 kind；写入 slot；seen[field] = true；
    动作：NeedFieldOrEnd，state = Fields
Fields + StructEnd ->
    检查所有 Required 字段已 seen；
    对缺失的 Optional/Default/Skipped 填 None/default；
    动作：Done，state = Done
```

- `match_key` 由宏生成：对 `Name`/alias 做字符串比较；对 `Tag` 做 `u64` 比较；
  对 `Index` 做下标比较。三种 key 可以同时支持，token 层决定实际发哪一种。
- `order == Fixed` 表示**声明顺序的子序列**：只要求 key 的下标严格递增，允许
  跳过 `Absent` 的 Optional 字段（`a`、`c` 出现而 `b` 缺失是合法编码）。
  重复由 seen 检查兜底。不能实现成「下一个未出现下标」，否则 Fixed + Absent
  的常规编码必然报错。
- `StructEnd` 不在 parser 的 key 分支里单独建模：`NeedFieldOrEnd` 同时接受
  `FieldKey` 或 `StructEnd`，因此空容器/字段全部结束都能在同一状态收尾。
  `NeedStructEnd` 仅作为「parser 能确定不会再出现 key」时的可选动作保留；
  第一版生成物不用它，以免把重复/逆序 key 变成 token 层错误。
- `StructBegin { count }` 的 count：framed 格式（JSON）只用于早期校验，语义
  正确性由 `StructEnd` 的 required 检查兜底；unframed 格式（MP）是结构长度，
  token 层据此合成 `StructEnd`。
- 空结构体 / 全 Optional：`N` 可为 0，或 `StructEnd` 立即到达；上述转移自然
  支持：`Start -> StructBegin -> Fields -> StructEnd -> Done`，Required 为空即成功。
- `SkipValue`：parser 对未知字段返回该动作；token 层解码/跳过一个值后回到
  `NeedFieldOrEnd`。第一版可先只实现 `Error`。
- 字段级 `Vec<T>`（叶子元素）：parser **不记录 count**；进入元素状态后返回
  `NeedElemOrEnd { kind, allow_null }`，每次 `ValueRef` 事件后回到同一状态，`SeqEnd` 后收字段。
  MP 由 token 层 `entries == count` 合成 `SeqEnd`，JSON 由 peek `]`/`,` 派发。
  固定 arity 的 tuple/union 仍用 `NeedSeqEnd`。

### 3.3 编码 generator 的生成

状态：

```rust
enum State {
    Start,
    Field { cursor: usize }, // 下一个待写字段下标
    End,
    Done,
}

struct Generator<'v> {
    value: &'v T,
    state: State,
    config: MessageConfig,
}
```

`next()`：

```text
Start ->
    count = present_count();       // 扫描全部字段
    动作：WriteStructBegin { count }，state = Field { cursor: 0 }
Field { cursor } ->
    从 cursor 开始找下一个 present 字段；
    找到 j：动作：WriteField { field_j: FieldRef, kind_j, value_j }；
    找不到：动作：WriteStructEnd，state = End
End -> 动作：Done，state = Done
```

`ack()`：

```text
StructBegin -> state = Field { cursor: 0 }
Field       -> state = Field { cursor: current + 1 }
StructEnd   -> state = Done
```

- `present_count()` 由宏生成，按 presence 扫描：
  - `Required`：恒计 1；
  - `Option<T>` + `Absent`：`is_some()` 计 1；
  - `Option<T>` + `Null`：恒计 1（None 写成 null）；
  - `#[denco(default)]`：默认恒计 1；若启用 `skip_default`，则 `value != default`
    才计 1（需要 `PartialEq`，后续配置）；
  - `Skipped`：计 0。
- `WriteStructBegin` 的 `count` 是实际写出的字段数，不是声明字段数；空容器时
  count 0。
- `FieldRef` 同时带 index/name/tag，token 层按 layout 选择写 name、tag 还是
  位置值；复合层不读 layout，也不持有格式 codec。
- 全 Optional 且全 None 时，动作序列是：
  `WriteStructBegin { count: 0 } -> ack -> WriteStructEnd -> ack -> Done`，
  没有字段级 ack；token 层写一个空 array/map。
- `Null` 表示时，字段仍逐个写出，count = N，ack 序列是 N 个字段。
- 位置模式下若存在「中间 Option 为 None」的洞：`Absent` 无法表示，配置必须
  选择 `Null` 占位或 `TrailingOnly`/`Error` 策略（见 §4.2）。

### 3.4 生成物的类型与命名

- `__DencoDecode{Type}`：parser 状态 + slots + `on_event` / `finish`。
- `__DencoEncode{Type}`：generator 状态 + 用户值引用 + `next` / `ack`。
- 生成的 parser/generator 是 `pub` + `#[doc(hidden)]`，因为它们出现在用户类型
  层 trait 的关联类型上。
- 宏不再生成持有格式子 codec 的父机；子 codec 由格式产品机持有。

### 3.5 产品机的生成（格式侧，一次）

每个格式 crate 写一次泛型产品机：

```rust
pub struct JsonMessageDecoder<M: TrMessageDecoder> {
    token: JsonTokenState,  // 格式相关
    parser: M,              // 用户类型专属
    total: usize,
}

impl<M: TrMessageDecoder> TrDecodeMachine for JsonMessageDecoder<M> { ... }
```

- 产品机对 `M` 泛型，不随用户类型增长；用户类型只提供 parser。
- 产品机负责：用 `DecodeAction` 驱动 token 层、把 token 事件交给 parser、错误
  rebase、`needed`、`total`。
- 编码产品机对 `EncodeAction<'v>` / `EncodeAck` 做同样的事。

## 4. 配置模型（第一版）

配置分三层：类型级（宏属性）、message 级（运行时语义策略）、格式级（运行时
语法/布局）。第一版只实现最小集合，但模型要能容纳后续扩展。

### 4.1 布局与 tag 宽度

```rust
pub enum StructLayout {
    Array,    // 位置：无 key，按声明顺序
    MapName,  // key = 字段名（字符串）
    MapTag,   // key = 字段 tag（u16 或 u32，由字段名计算）
    MapIndex, // key = 字段下标（整数）
}

pub enum TagWidth {
    U16,
    U32,
}
```

- `StructLayout` 是格式级配置；`TagWidth` 是**类型级配置**（derive 属性，默认
  `u32`），不进入 `MessageConfig`。
- 承载方式（已定）：用户类型层 parser 提供关联 const `const TAG_WIDTH: TagWidth`；
  产品机对 parser 泛型，token 层读写 MapTag key 时直接使用 `M::TAG_WIDTH`，
  不再从 `MessageConfig` 读另一个宽度。格式构造产品机时用同一个 const/类型
  参数实例化，宽度不一致在类型层面不成立，而不是等运行时才发现。
- JSON：`MapName`（对象）。
- MP：`Array` / `MapName` / `MapTag` / `MapIndex` 都可能；由 `MpEncodeCtx` 的
  预设选择。`MapTag` 的 wire key 只能是 `u16` 或 `u32`，由 `TAG_WIDTH` 决定。
- parser 不关心 layout；token 层把 wire 上的 key 转成 `FieldKey`，位置模式转成
  `FieldKey::Index(i)`。

### 4.2 字段存在性与空容器

```rust
pub enum FieldPresence {
    Required,
    Optional, // Option<T> / #[denco(default)]
    Skipped,  // #[denco(skip)]
}

pub enum OptionRepr {
    Absent, // None 不写 key / 不占位置
    Null,   // None 写显式 null/nil
}

pub enum CountPolicy {
    Exact,  // 容器条目数必须等于字段数（全 Required / MP Array）
    Range,  // required_count ..= total_count
    Ignore, // 不校验 count（JSON 无 count；framed map 的冗余 count）
}

pub enum HolePolicy {
    TrailingOnly,     // 只允许尾部 Optional 缺失
    NullPlaceholder,  // 缺失写 null 占位
    Error,            // 直接拒绝
}
```

- `allow_empty`：全 Optional / 全 Skipped / 零字段时，空 array/map 是否合法。
  **由格式 context 显式配置**，不从 presence 自动推导；parser 的 required
  检查仍是兜底。检查时机是**容器真正结束时按实际 entry 数（0 个）判定**，
  不是 header 的 count；framed 格式的 count 可能只是冗余提示，与实际条目数
  不一致时不能据此误判。
- `count` 的语义按框架分：
  - framed（JSON 风格，有 end tag）：count 是早期校验；`StructEnd` 时的
    required 检查才是语义权威；
  - unframed（MP 风格，无 end tag）：count 就是容器长度，token 层必须用它
    决定何时结束；`Ignore` 只跳过数值校验，不能跳过长度语义。
- count 默认值（已定）：JSON 无 count（`Ignore`，`StructBegin { count: None }`）；
  MP Array = `Exact`；MP Map = `Range`。
- 空结构体 / 全 Optional：
  - `Absent` 编码：`present_count() == 0` → `WriteStructBegin { count: 0 }` +
    `WriteStructEnd`；
  - `Null` 编码：count = N，逐个写 null；
  - 解码：`StructBegin` + `StructEnd` → 填默认/None，Required 为空则 `Done`。
- `OptionRepr` 默认：Map = `Absent`，Array = `NullPlaceholder`（已确认）。
- `OptionRepr::Null` 时字段仍然逐个出现，count = N；`Absent` 时空字段不占 count。
- 位置模式 + `Absent` + 中间字段为 None：位置会错位；用 `HolePolicy` 限制：
  - `TrailingOnly`：只允许尾部 Optional 缺失；
  - `NullPlaceholder`：缺失写 null，占位；
  - `Error`：直接拒绝。

### 4.3 字段 key 与 tag 碰撞解决（类型级）

- 类型级：每个字段在宏展开时确定规范名、别名列表、tag 和下标，全部进入 parser
  的 schema。`TagWidth` 是类型级配置（第一版：
  `#[denco(tag_width = "u16" | "u32")]`，默认 `u32`），决定 tag 值域与碰撞检查，
  **不是** `MessageConfig` 的运行时字段。
- 格式级：`StructLayout` 决定 wire 上用 name / tag / index；token 层只负责读/写
  对应类型的 key，不参与“哪个字段匹配哪个 key”的判断。
- `MapTag`：wire key 只能是 u16/u32；最终 tag 在宏展开时算好，写进 parser 的
  schema 与 `EncodeAction`；token 层只按 `M::TAG_WIDTH` 读写 u16/u32。只要
  类型配置了 `TagWidth`（默认就有），parser 的 `match_key`/`on_event` 就包含
  tag 分支；运行时选择 Name/Index 时这些分支不会被触发，但状态机本身是
  tag-aware 的。
- 别名：解码接受别名；编码写规范 key。
- enum：后续用 `VariantKey`（variant name/tag）扩展同一套 key 模型；不在本轮。

#### 4.3.1 tag 计算与碰撞解决

目标：同一结构体内的字段 tag 必须唯一，算法确定、可复现；用户不需要手工处理
碰撞。

1. **显式 tag 优先**：`#[denco(tag = N)]` 先占位；检查 N 在 `TagWidth` 值域内、
   且不与其它显式 tag 重复。显式 tag 互相重复 → 编译错误（用户显式指定冲突，
   不能静默改）。
2. **计算 tag**：对没有显式 tag 的字段，按声明顺序：
   - `candidate = truncate(FNV-1a32(canonical_name), TagWidth)`；
   - 若与已分配 tag 冲突，进入 rehash：
     `candidate = truncate(FNV-1a32(canonical_name || 0x1F || salt_be32), TagWidth)`；
   - `salt` 从 1 开始递增，直到候选值不与任何已分配 tag 冲突；分配后固定。
3. **值域耗尽**（例如 u16 下字段数 > 65536）→ 编译错误。
4. 最终 tag 是宏展开时的常量；运行时不再计算 hash，token 层只读写 u16/u32。
5. **确定性/兼容性**：tag 由规范字段名、声明顺序、显式 tag、`TagWidth` 和本
   算法共同决定；改字段名/顺序/宽度/算法都会改变 wire tag，属于 wire 兼容性
   变更。算法版本要写进文档，宏升级不能静默改变 tag。

碰撞示例（u16）：`f999` 与 `f1194` 的 FNV-1a 32 低 16 位同为 `11782`；
rehash 后第二个字段得到 `2680`，最终 tag 为 `[11782, 2680, 60730]`。
u32 下两者完整 FNV 值不同，不需要 rehash。

### 4.4 顺序、未知字段、重复字段（message 级）

```rust
pub enum OrderPolicy {
    Fixed, // 声明顺序的子序列：允许跳过 Absent 字段，只拒绝逆序
    Any,   // 任意顺序；parser 用 seen 集合
}

pub enum UnknownPolicy {
    Error,
    Skip, // parser 返回 SkipValue；token 层跳过一个值
}

pub enum DuplicatePolicy {
    Error,
    First,
    Last,
}
```

- 默认：Array = `Fixed`，Map = `Any`（已确认）；`Fixed` 在 map 布局下也可以
  显式启用（JSON 对象按固定顺序写/校验），不是位置模式专属。
- 第一版 `unknown` / `duplicate` 只实现 `Error`（已确认）；`Skip` / `First` /
  `Last` 的原语与配置位保留，后续再实现。
- 全 Optional + `Any` 时，parser 的 `StructEnd` 必须能接受任意子集；seen 集合
  自然支持。

### 4.5 配置归属

第一版用一个统一的运行时配置对象，产品机把它同时交给 token 层和 parser：

```rust
pub struct MessageConfig {
    pub layout: StructLayout,
    pub count: CountPolicy,
    pub allow_empty: bool,
    pub positional_holes: HolePolicy,
    pub option_repr: OptionRepr,
    pub order: OrderPolicy,
    pub unknown: UnknownPolicy,
    pub duplicate: DuplicatePolicy,
}
```

| 配置 | 归属 | 谁使用 |
| --- | --- | --- |
| 字段名 / 别名 / tag / presence / kind | 类型级（宏） | parser/generator |
| `layout` | 格式级 | token 层 |
| `TAG_WIDTH` | 类型级（宏属性） | parser 关联 const；token 层按 layout 读它 |
| `count` | 格式级（显式配置） | token 层（早期/长度校验） |
| `allow_empty` | 格式级（显式配置） | token 层在容器结束时按 entries==0 检查 |
| `option_repr` | message 级 | generator + token 层（null 写法） |
| `order` / `unknown` / `duplicate` | message 级 | parser |
| `positional_holes` | 格式级 | token 层/generator |
| 字段 tag 计算 | 类型级（宏） | parser schema / `EncodeAction` |

`TagWidth` 不在 `MessageConfig` 里；它在编译期决定 tag 值域、碰撞检查与
wire key 宽度。parser 提供关联 const `TAG_WIDTH`，产品机的 MapTag token 层
直接读它；格式用同一个 const/类型参数实例化产品机，因此不存在「格式宽度与
parser 宽度不一致」的运行时状态。

产品机由格式 crate 构造，它同时持有 token 层和 parser，两者拿到同一个
`MessageConfig`（由格式 context 统一生成），避免 layout 与 key/option 配置不一致。
各字段的“归属”只是说明谁读取它，不代表分成多个对象。

### 4.6 空 tuple / 全 Option 的 ack 序列

这是配置影响状态机复杂度的关键例子：

- `Absent` + 全 None：
  - encode：`WriteStructBegin { count: 0 }` → `WriteStructEnd`；没有字段 ack；
  - decode：`StructBegin { count: 0 }` → `StructEnd` → 全填 None。
- `Null` + 全 None：
  - encode：count = N，每个字段写一个 null；N 个字段 ack；
  - decode：每个字段先 `FieldKey` 再 `ValueRef::Null`，parser 存 `Some(None)`。
- 部分 Some：
  - `Absent`：count = Some 的个数；encode 跳过 None 字段，ack 只对应写出的字段；
  - `Null`：count = N；所有字段都写。
- parser 的 `present_count()` / `next` 扫描负责这个差异；token 层只按 action
  写/读。ack 数量由实际写出的字段决定，不由声明字段数决定。

## 5. 设计约束（已确认）

1. **窗口无关**：产品机的 `feed` 与窗口来源无关；1 字节窗口必须能推进；
   同一产品机类型同时服务同步和异步 driver。
2. **层内无 async/IO**：复合 parser/generator 与 token 层都不含 `async` /
   `.await` / IO；driver 只借窗口、提交 `read` / `written`。
3. **all-Optional / 空容器**：`Absent` 空容器的动作序列只有 begin/end；
   `Null` 空容器 count = N、N 个字段 ack；部分 Some 由 generator 的 present
   扫描跳过。
4. **key 匹配归 parser**：token 层只读/写 key；`NeedFieldOrEnd` 表示「key 或
   StructEnd」，token 层按首字节派发。`Fixed` = 声明顺序子序列，允许跳过
   `Absent` 字段；`Any` 用 seen 集合。
5. **tag 归 parser**：`TAG_WIDTH` 是 parser 关联 const；最终 tag 是宏展开常量，
   进入 parser 的 `match` 分支；token 层只按 `M::TAG_WIDTH` 读写 u16/u32。
6. **第一版策略**：`unknown` / `duplicate` = `Error`；JSON 无 count
   （`Ignore`）、MP Array = `Exact`、MP Map = `Range`；`allow_empty` 在容器
   真正结束时按 `entries == 0` 检查；`OptionRepr` 默认 Map = `Absent`、
   Array = `NullPlaceholder`。

## 6. 与现有实现的关系

- 旧单层方案（派生结构体持有字段子 codec 的 GAT 投影、`TrEncodeValue` /
  `TrDecodeValue`、`TrEncodeCtx` / `TrDecodeCtx`、薄包装）不再作为目标 API。
- 保留复用：`TrEncoder<T>` / `TrDecoder<T>`、`TrEncodeMachine` /
  `TrDecodeMachine`、字节层错误偏移、现有 u64/str/bytes/数组 codec、
  format-layer、同步/异步 driver。
- 新增：原语类型、用户类型层 parser/generator trait、格式侧泛型产品机。
- 迁移顺序：事件级/配置级状态机 → 字节级产品机 → JSON/MP token 层 → 宏生成。

## 7. 待定

1. 原语命名与可见性：`TrMessage*` / `TrToken*` 的最终名字。
2. `StructBegin/SeqBegin { count: Option<usize> }` 已定（MP `Some`、JSON `None`）。
3. `NeedStructEnd` 已定：第一版不构造、原语保留，保留理由写入公开 API 文档；
   若后续用于「字段已耗尽」严格校验，需接受重复/逆序 key 以 token 错误呈现。
4. 未知字段跳过的 token 层能力（`SkipValue`）：MP 与 JSON 产品机已实现
   （JSON 为宽松扫描）；其它格式待做。
5. `OptionRepr::Null` 的槽类型；null 的 kind 已定为字段期望 kind。
6. 位置模式中间 Optional 的 `HolePolicy` 默认值（已定 Array = NullPlaceholder，
   其它组合仍待定）。
7. enum / 嵌套用户类型：事件流扁平化 + parser 栈/子机；本轮不做，但原语要能
   容纳 `VariantKey` 与嵌套 `StructBegin/StructEnd`。
8. 产品机与 `TrEncoder`/`TrDecoder` 对象/machine 的分工：字节级探针已确认
   「产品机作为 machine、encoder/decoder 持有 parser/state/config」的形状可行；
   剩余是公开类型路径与命名。
9. 公共枚举封闭（不加 `#[non_exhaustive]`），新增 `TokenKind`/动作/事件变体视为
   breaking，0.x 接受；derive 生成物穷尽 match。
10. `NeedElemOrEnd { kind, allow_null }` 只覆盖 leaf 元素（`allow_null` 支持
    `Vec<Option<T>>` 的 null 元素）；`Vec<用户类型>` 的元素形态扩展用
   独立 `ElemKind`（`Value`/`Struct`/`Seq`/`Enum`），不往 `TokenKind` 加
   `Mixed`/`Obj`；固定 arity 仍用 `NeedSeqEnd`。

---

## 8. 实现后回填：生成物形状与已用原语（2026-12-05）

`denco_macro` 已按本文 §3 的算法生成状态机（提交 `138b1b2`/`03b0da8`/`04a8a28`）。
实现中的具体形状：

- **struct parser**：状态 `Start -> Fields -> {Value|SeqBegin|SeqBeginOrNull|
  SeqElem|Child} -> Done`；`seen_: u64` 位图 + `last_index_`；schema 匹配函数按
  `FieldKey::{Name,Tag,Index}` 三形态生成；`StructEnd` 处做 required 检查并构造
  输出。`NeedStructEnd` 不被生成物构造（沿用 §3.2 决策）。
- **struct generator**：eager cursor 状态机（`Start/Fields/FieldBegin/SeqElem/
  FieldEnd/ChildBegin/ChildActive/Done`）；发出动作时立即推进自身状态，`ack` 只在
  活跃子机时转发；`present_count` 在构造时按 `MessageConfig.option_repr` 计算。
- **enum parser**：外层 `NeedSeqBegin`（count 固定 2）→ `NeedVariantTag`；
  `VariantTag`/`VariantName` 双事件经同一 variant 匹配（名字含 alias）；payload
  状态按 unit/newtype/Vec/tuple/struct/嵌套子机分派；payload 完成 → `NeedSeqEnd`
  关闭 union。struct variant 复用与 struct 相同的字段状态（seen/顺序/重复策略）。
- **enum generator**：`WriteSeqBegin{2}` → `WriteVariantTag{tag,width,name}` →
  payload（unit=nil、newtype 直接值、tuple/Vec=内层数组、struct=map、嵌套=子机
  动作）→ `WriteSeqEnd`；`WriteVariantTag` 是独立状态（实现中曾漏发，测试
  `derive_enum_mp_roundtrip_` 逐字节暴露并修复）。
- **嵌套**：父 parser/generator 对子机类型泛型（子机是 RPIT opaque 类型，无法
  命名），入口处用 `<T>::denco_decoder/encoder` 构造；详见
  `2026-12-05-derive-user-entry.md` §6.2。
- 已用到的 token 层能力：`FieldKey` 三形态、`VariantTag`/`VariantName`、
  `SkipValue`（unknown=Skip / duplicate=First）、`OptionRepr` 双表示、
  `NeedElemOrEnd{kind, allow_null}`（leaf/Vec<Option<leaf>>）、`CountMismatch`
  的早期 count 校验；`NeedStructBeginOrNull`/`NeedSeqBeginOrNull` 未被生成物使用
  （`Option<用户类型>` 暂不支持）。
- `Fixed` 语义按 §3.2「声明顺序子序列」实现：只比较当前 key 下标是否严格递增，
  允许跳过 Absent 的可选字段；duplicate=Last 时允许覆盖并重新收值。
- 生成物错误：语义错误统一 `TrMessageError`，由产品机附加偏移；嵌套错误透传
  （测试 `derive_nested_missing_field_` 覆盖）。
