# 复合层公共 API 形状（abs_denco::message）

> **当前结论**：复合层原语、parser/generator trait、错误与配置全部提升到
> `abs_denco::message`；事件只借出 `ValueRef`（不携带 owned 值），v0.2 只定义
> `TrMessageDecoder` / `TrMessageEncoder` 两个机器 trait（不引入用户类型层工厂
> trait，用户入口留 derive 阶段）；流式/转义走 span + scratch；错误名
> `TrMessageError`；公共枚举封闭（新增变体视为 breaking）；用户入口已定
> （derive 方案 A：私有生成物 + RPIT + format crate 泛型 wrapper）。

## 1. 背景与约束

- 每个新格式（MP / JSON / 未来 YAML/TOML）都复用同一套复合层原语与 trait；
  格式差异只允许出现在 token 层/产品机。
- 复合层必须 `no_std`（`abs_denco` 是 `#![no_std]` + `extern crate alloc`），
  原语本身不分配、不持有 owned 值。
- derive 生成物是「每类型一个状态机 + 静态子机组合」；方案 A 下生成物**私有**，
  由用户类型上的 inherent RPIT 方法（`denco_decoder` / `denco_encoder`）隐藏，
  双 crate 探针已验证跨 crate 不触发 `private_interfaces`；公共契约只有
  `TrMessageDecoder` / `TrMessageEncoder` 两个机器 trait 与 format crate 的
  `MpDecoder`/`MpEncoder`/`JsonDecoder`/`JsonEncoder` wrapper。
- 已定决策（见 `2026-12-04-v0.2-design.md` §2.7/§6）：
  - `NeedFieldOrEnd` / `NeedElemOrEnd` 命名析取，禁止动作集合；
  - `count: Option<usize>`（JSON `None`、MP `Some(n)`）；
  - 事件只携带 `ValueRef`，消息层分配；
  - 公共枚举封闭，新增变体视为 breaking（0.x 接受）；
  - 原语提升到 `abs_denco`。

## 2. 模块与导出

```text
crates/abs_denco/src/message/
├── mod.rs          // 只导出、不写逻辑（逐项 pub use）
├── primitives_.rs  // TagWidth / TokenKind / FieldKey / FieldRef / ValueRef /
│                   // TokenEvent / DecodeAction / EncodeAction / EncodeAck
├── config_.rs      // MessageConfig / OrderPolicy / UnknownPolicy /
│                   // DuplicatePolicy / OptionRepr
├── error_.rs       // TrMessageError
├── decoder_.rs     // TrMessageDecoder
└── encoder_.rs     // TrMessageEncoder
```

- 用户以 `abs_denco::message::{...}` 使用；不在 crate 根做二次全量 re-export，
  避免与 `de`/`en` 名字空间混淆。
- 本模块核心代码不依赖 `alloc`（`ValueRef` 借用；`TrMessageError` 无分配）。

## 3. 原语

```rust
pub enum TagWidth { U16, U32 }
impl TagWidth {
    pub const fn bytes(self) -> usize;
    pub const fn mask(self) -> u32;
}

/// 叶子值的语义种类（P1 已扩展；新增变体视为 breaking）。
pub enum TokenKind {
    U8, U16, U32, U64, U128,
    I8, I16, I32, I64, I128,
    F32, F64,
    Bool, Char, Unit,
    String, Bytes,
}

pub enum FieldKey<'k> {
    Name(&'k str), // JSON 对象 key；借用 token 层本次解析出的名字
    Tag(u32),      // MP MapTag
    Index(usize),  // 位置容器
}

pub struct FieldRef {
    pub index: usize,
    pub name: &'static str,
    pub tag: u32,
}

/// 事件里借出的值；有效期只到本次 `on_event` 调用。
/// 每个标量 kind 一个载荷变体；因含 f32/f64 只实现 PartialEq（不再 Eq）。
pub enum ValueRef<'k> {
    U8(u8), U16(u16), U32(u32), U64(u64), U128(u128),
    I8(i8), I16(i16), I32(i32), I64(i64), I128(i128),
    F32(f32), F64(f64),
    Bool(bool), Char(char),
    String(&'k str),
    Bytes(&'k [u8]),
    Null,
}

/// 未知长度序列的元素形态（P2 拍板；详见 2026-12-05-p2-containers-and-allocator.md §1）。
pub enum ElemKind {
    Value(TokenKind),
    Struct { key_width: TagWidth },
    Seq,
}

pub enum TokenEvent<'k> {
    StructBegin { count: Option<usize> }, // JSON None；MP Some(len)
    StructEnd,
    SeqBegin { count: Option<usize> },
    SeqEnd,
    // 自由 map（运行时任意 key 的 map）：JSON `{` / MP 普通 map 头。
    MapBegin { count: Option<usize> },
    MapEnd,
    VariantTag(u32),      // MP union
    VariantName(&'k str), // JSON union
    FieldKey(FieldKey<'k>),
    Value { kind: TokenKind, value: ValueRef<'k> },
    // 容器位置的显式 null（容器型 Option，如 Option<Inner>/Option<Vec<T>>）；
    // 无 kind。leaf Option 仍用 Value { kind, value: Null }。
    Null,
}

pub enum DecodeAction {
    NeedStructBegin { key_width: TagWidth },
    // 容器型 Option：先探测格式显式 null（MP nil / JSON null），
    // 是则发 TokenEvent::Null，否则按对应 begin 继续。
    NeedStructBeginOrNull { key_width: TagWidth },
    NeedStructEnd, // v1 不构造；保留给严格校验扩展（理由写入 API 文档）
    NeedSeqBegin,
    NeedSeqBeginOrNull,
    NeedSeqEnd,
    NeedVariantTag { tag_width: TagWidth },
    NeedFieldOrEnd,
    // 元素 / 显式 null（allow_null）/ SeqEnd；elem 描述元素形态。
    NeedElemOrEnd { elem: ElemKind, allow_null: bool },
    // 自由 map：读 map 头 / 读 entry key 或 map 结束。
    NeedMapBegin,
    NeedEntryOrEnd { key: TokenKind },
    NeedValue { kind: TokenKind },
    Done,
    // token 层跳过一个完整值后回到 NeedFieldOrEnd；MP 产品机已实现。
    SkipValue,
}

pub enum EncodeAction<'v> {
    WriteStructBegin { count: usize, key_width: TagWidth },
    WriteStructEnd,
    WriteSeqBegin { count: usize },
    WriteSeqEnd,
    WriteMapBegin { count: usize },
    WriteMapEnd,
    // key 的 kind/value 语义；容器 value 用 Begin/End 组合。
    WriteEntryBegin { kind: TokenKind, value: ValueRef<'v> },
    WriteEntryEnd,
    WriteEntry {
        key_kind: TokenKind,
        key: ValueRef<'v>,
        value_kind: TokenKind,
        value: ValueRef<'v>,
    },
    WriteVariantTag { tag: u32, width: TagWidth, name: &'static str },
    WriteFieldBegin { field: FieldRef, key_width: TagWidth },
    WriteFieldEnd,
    WriteField {
        field: FieldRef,
        key_width: TagWidth,
        kind: TokenKind,
        value: ValueRef<'v>,
    },
    WriteValue { kind: TokenKind, value: ValueRef<'v> },
    Done,
}

pub enum EncodeAck {
    StructBegin,
    StructEnd,
    SeqBegin,
    SeqEnd,
    MapBegin,
    MapEnd,
    EntryBegin,
    EntryEnd,
    Entry,
    VariantTag,
    FieldBegin,
    FieldEnd,
    Field,
    Value,
}
```

约定：

- **显式 null 的两种表示**：leaf `Option<T>`（字段或 `Vec<Option<T>>` 元素）用
  `Value { kind, value: ValueRef::Null }`（`kind` 是 `T` 的类型信息）；容器型
  `Option<struct>`/`Option<seq>` 用 `TokenEvent::Null`（无 kind），由
  `NeedStructBeginOrNull`/`NeedSeqBeginOrNull` 在 token 层探测后发出。
  元素位置用 `NeedElemOrEnd { elem, allow_null }`：`elem = ElemKind::Value(kind)`
  时 `allow_null=true` 额外接受显式 null 并发 `Value{kind,Null}`；`elem =
  Struct{..}`/`Seq` 时显式 null 发 `TokenEvent::Null`。`allow_null=false` 即旧语义。
- **自由 map**：`NeedMapBegin` → `MapBegin`，之后 `NeedEntryOrEnd { key }`；
  key 只支持 String 与整数 kind（JSON 对象 key 字符串 ↔ 整数十进制），
  entry 的 value 动作由 parser 收到 key 事件后返回。细节见
  `2026-12-05-p2-containers-and-allocator.md` §2.2。
- **封闭枚举**：不加 `#[non_exhaustive]`；新增变体是 breaking，derive 生成物
  可以穷尽 `match`。
- **生命周期**：`TokenEvent<'k>` / `FieldKey<'k>` / `VariantName<'k>` /
  `ValueRef<'k>` 的借用只在本次 `on_event` 内有效；parser 生成物不得把它们
  存进状态或槽。
- `EncodeAction` 的 `count` 用 `usize`（写出方永远知道实际数量）；
  解码事件用 `Option<usize>`（格式可能没有长度头）。
- `FieldRef` 同时带 index/name/tag；编码侧由 token 层按 layout 选用，复合层
  不读 layout。
- `NeedStructEnd` 保留但 v1 不使用：若启用会把重复/逆序 key 降级成 token 层
  错误。`SkipValue` 已由 MP 产品机实现（未知字段跳过：token 层跳过一个完整值后
  回到 `NeedFieldOrEnd`）；其它格式与 derive 生成物待接。

## 4. 用户类型层入口（derive 方案 A 已定）

v0.2 只定义两个机器 trait：`TrMessageDecoder` / `TrMessageEncoder`；**不引入
用户类型层工厂 trait**。用户入口由 derive + format wrapper 组合提供（方案 A，见
`2026-12-05-derive-user-entry.md`，双 crate 探针已验证）：

1. derive 为每个用户类型生成**私有** `__DencoDecode{Type}` /
   `__DencoEncode{Type}`（不 `pub`、不 `doc(hidden)`，由 RPIT 隐藏），并在用户
   类型上生成 inherent 方法：

   ```rust
   impl Sample {
       pub fn denco_decoder(
           config: &abs_denco::message::MessageConfig,
       ) -> impl TrMessageDecoder<Output = Self>;

       pub fn denco_encoder(
           &self,
           config: &abs_denco::message::MessageConfig,
       ) -> impl TrMessageEncoder<'_>;
   }
   ```

   默认方法名固定为 `denco_decoder`/`denco_encoder`；重名即编译错误
   （E0592/E0201），derive 阶段提供改名属性
   `#[denco(decoder = "...", encoder = "...")]` 作为逃生口。

2. format crate 在 `message` 模块提供用户入口 wrapper（raw 机器
   `MpMessageDecoder`/`MpMessageEncoder` 保留给驱动/测试，不重命名）：
   `mp_denco::message::{MpDecoder<P>, MpEncoder<'v, G>}`、
   `json_denco::message::{JsonDecoder<P>, JsonEncoder<'v, G>}`。wrapper 内部持有
   parser/generator + 产品机 state + 格式配置（`Copy`），构造器：
   `MpDecoder::new(parser, MpFormatConfig)` /
   `MpEncoder::new(generator, MpFormatConfig)`（JSON 同构）。
   - 解码 wrapper 实现 blanket `impl<P: TrMessageDecoder> TrDecoder<P::Output>`；
     `T` 由 `P::Output` 决定，用户不需要 `TrDecoder<T>` turbofish；
   - 编码 wrapper 实现 `impl<'v, G, T> TrEncoder<T> for MpEncoder<'v, G>`；
     `T` 只出现在 trait ref（不触发 E0207），使用侧在 driver 调用点给一次 `T`
     锚点（典型 driver 本身以 `T` 为泛型实参）。

3. 配置约定：format config 已含 message config（MP：
   `MpFormatConfig { layout, message }`；JSON：`JsonFormatConfig { message }`）。
   parser/encoder 方法收 `&MessageConfig`，推荐统一写成
   `Sample::denco_decoder(&format_config.message)`，避免双份配置不一致。

4. `TAG_WIDTH` 由 derive 属性提供（`#[denco(tag_width = "u16")]`，默认 `u16`；
   MP `MapTag` u32 时显式标注；JSON 忽略），仍只放在
   `TrMessageDecoder`/`TrMessageEncoder` 上（format 侧通过
   `<P as TrMessageDecoder>::TAG_WIDTH` 取得）。

6. **derive 已落地**（`denco_macro`，提交 `138b1b2` / `03b0da8` / `04a8a28` /
   `9cd0ccf`）：
   - `#[derive(Encode)]` / `#[derive(Decode)]` 生成私有 `__DencoEncode{Type}` /
     `__DencoDecode{Type}` 与 `denco_encoder`/`denco_decoder` inherent 入口；
   - 支持具名 struct、enum 四种 variant、嵌套用户类型（父机以泛型静态子机
     组合，跨模块/跨 crate 无需命名生成物）；
   - 属性语法：类型级 `tag_width = "u16"|"u32"`（默认 u16）、
     `decoder = "..."`/`encoder = "..."`；字段/variant 级 `rename`、`alias`
     （可重复）、`tag = N`、`default`、`skip`；
   - 未知/重复/顺序策略由生成的 parser 读 `MessageConfig`；
   - 暂不支持 `Option<用户类型>`、`Vec<用户类型>`（P2）、tuple variant 的
     `Vec` 元素、泛型用户类型、tuple struct、union；字段数上限 64（seen 位图）。
   - 设计取舍见 `2026-12-05-derive-user-entry.md` 附「实现后回填」与
     `2026-12-04-derive-sans-io.md` 的生成物补充。

5. 用户类型层的 allocator/借用投影（§4 之后）仍等 P2/P3；P3 借用输出需要第二个
   wrapper（`MpBorrowingDecoder<P, T>`）或给 wrapper 加 `T` 参数，不阻碍方案 A。

## 5. 机器 trait

```rust
pub trait TrMessageDecoder {
    type Output;
    const TAG_WIDTH: TagWidth;

    fn start(&self) -> DecodeAction;
    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError>;
    /// 取走输出；Err(Self) 表示协议未完成，调用方可丢弃。
    fn finish(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}

pub trait TrMessageEncoder<'v> {
    const TAG_WIDTH: TagWidth;

    fn next(&mut self) -> EncodeAction<'v>;
    fn ack(&mut self, ack: EncodeAck);
}
```

- `finish` 沿用「成功移出 / 失败归还 Self」的形状（与现有
  `TrDecoder::try_into_output` 一致）；缺字段等语义错误在 `on_event` 的
  `StructEnd` 处已报，`finish` 的 Err 只表示协议未完成。
- 产品机是唯一知道窗口/累计偏移的层：token 错误与格式错误由它 rebase，
  `TrMessageError` 自身不带偏移（格式错误类型携带 offset）。
- 生成物错误：`TrMessageError` 是复合层语义错误；format 产品机的错误类型把它
  包装进自己的 `TrDecodeError` 实现。实现后回填：生成物是**私有**类型（由
  RPIT 隐藏），不是 §9 早期设想的 `pub + #[doc(hidden)]`。

## 6. 错误类型

```rust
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
impl core::error::Error for TrMessageError {}
impl core::fmt::Display for TrMessageError { ... }
```

- 封闭枚举；新增错误变体视为 breaking（0.x 接受）。
- 不带 offset；offset 由产品机按「本次 feed 已消费量 + 累计」附加。
- `Display` 用中文语境描述（与仓库文档语言一致，代码标识用英文）。

## 7. 配置

```rust
pub struct MessageConfig {
    pub order: OrderPolicy,       // Any | Fixed
    pub unknown: UnknownPolicy,   // Error | Skip（v1 只 Error）
    pub duplicate: DuplicatePolicy, // Error | First | Last（v1 只 Error）
    pub option_repr: OptionRepr,  // Absent | Null
}

pub enum OrderPolicy { Any, Fixed }
pub enum UnknownPolicy { Error, Skip }
pub enum DuplicatePolicy { Error, First, Last }
pub enum OptionRepr { Absent, Null }
```

- `MessageConfig` 放 `abs_denco::message`；格式级配置（layout/count/
  allow_empty/holes）留在 format crate 的 Ctx 里。
- 产品机把同一份 `MessageConfig` 交给 token 层（`option_repr`）与 parser
  （order/unknown/duplicate）。
- 默认值由 format crate 给出（JSON = Any/Absent；MP Array = Fixed/Null 等），
  复合层不猜格式。
- v1 只实现 `Any`/`Error`/`Error`/`Absent`+`Null`；其余变体先保留为闭集值，
  遇到时再实现（未实现的组合返回明确错误，不静默降级）。

## 8. span/sink 与临时值落地（ValueRef-only 的契约）

token 事件只给 `ValueRef<'k>`，因此 token 层必须在「借输入」与「临时物化」之间
二选一：

| 路径 | 条件 | token 层行为 | 消息层行为 |
| --- | --- | --- | --- |
| span | 稳定输入、无转义、单窗口连续 | 直接借输入 `&str`/`&[u8]` | `on_event` 内拷入终槽 |
| scratch | 流式/跨窗口/需反转义 | 写入 token 层/decoder 持有的临时缓冲（allocator 来自 `DecoderCtx`） | `on_event` 内从借用拷入终槽 |
| sink（P3 优化） | 同上 | 写入消息层提供的目标 | 免二次拷贝；配合 arena/借用投影 |

**v0.2 采用 span + scratch**：

- scratch 是**临时缓冲、不是输出**，所有权属于 decoder/format 层，allocator
  由 `DecoderCtx` 提供；输出分配仍由消息层槽完成（符合“消息层分配”）。
- `ValueRef` 借用 scratch，只在 `on_event` 调用内有效；parser 必须同步拷入槽。
- 二次拷贝的代价 v0.2 接受；P3 用 sink 路径消掉（配合借用/arena 投影）。
- 1 字节窗口下任何路径都不能要求“连续性”，跨窗口必须走 scratch；
  `NotContiguous` 不应作为事件值出现（是否保留为内部诊断可再议）。

**已定**：v0.2 采用 span + scratch；消息层 sink（免二次拷贝）留 P3 与借用/arena
投影一起做。

## 9. 生成物与迁移

- derive 生成物：`__DencoDecode{Type}` / `__DencoEncode{Type}`，`pub` +
  `#[doc(hidden)]`；实现 `TrMessageDecoder` / `TrMessageEncoder`，并由 derive
  为用户类型实现 `TrMessageDecodable` / `TrMessageEncodable`。
- 旧单层 API 删除：`TrDecodable` / `TrDecodeCtx` / `TrDecodeValue`、
  `TrEncodable` / `TrEncodeCtx` / `TrEncodeValue` 及旧宏生成物；分两步：
  1. additive 提升 `abs_denco::message` + 探针测试迁入 `crates/mp_denco/tests`、
     `crates/json_denco/tests`（已完成）；
  2. 删除旧 API 与 `denco_macro` 旧生成路径。**已完成**（迁移提交
     `78e3388`）：
     - `denco_macro` 旧生成路径已随 derive 重写删除（`138b1b2` 起）；
     - `abs_denco` 的 `de`/`en` 旧用户类型层（`ctx_` / `decodable_` /
       `encodable_` / `value_` / `example_`）已删除，只保留
       `decoder_` / `encoder_` / `machine_` / `error_` / `status_` 基础
       sans-io 层；
     - `mp_denco` / `json_denco` 的旧单层格式上下文 `ctx_` 已删除；其
       `str_` / `u64_` / `bytes_` / `vec_u64_` / `borrowing_str_` 等叶子 codec
       因新消息层仍复用而保留；
     - 依赖旧 API 的 `two_layer_*`、`derive_probe_` 测试已删除；
       `tests/support` 因 `async_runtime_` 仍使用而保留。
- 现有探针（`probes/pg_probe` 等）是 owned `Value` 形状的历史证据；提升后由
  正式测试替代，`probes/` 已整体删除（`2f10ff1`）。

## 10. 待拍板清单

已定：

1. **不引入**用户类型层工厂 trait；v0.2 只保留 `TrMessageDecoder` /
   `TrMessageEncoder`；用户入口已定（derive 方案 A：私有生成物 + RPIT +
   `MpDecoder`/`MpEncoder`/`JsonDecoder`/`JsonEncoder` wrapper；双 crate 探针
   已验证），详见 `2026-12-05-derive-user-entry.md`。
2. v0.2 流式/转义采用 **span + scratch**；sink 留 P3。
3. 模块名 `abs_denco::message`；配置 `MessageConfig` 放该模块，字段为四个策略。
4. 错误类型名 `TrMessageError`（与 `TrDecodeError`/`TrEncodeError` 风格一致）。
5. 原语名按本文档。
6. `TrMessageError::OrderViolation` 已加（`OrderPolicy::Fixed` 顺序违规；
   breaking，已接受）。
7. MP 产品机已实现三种 struct 布局（MapTag/MapName/Array）、
   `OptionRepr::Null`、`SkipValue`（unknown=Skip）与 duplicate First/Last、
   order Fixed 策略；JSON 产品机已实现对象/数组/2 元数组 enum、字符串转义、
   `null`、未知长度数组、SkipValue 与同样三项策略（SkipValue 为宽松扫描）；
   这些是 format 侧行为，不改变本模块原语契约。

8. 自由 map 协议已定（方案 2：通用 key）：`NeedMapBegin` /
   `NeedEntryOrEnd{key}` / `MapBegin`/`MapEnd` / `WriteMapBegin` /
   `WriteMapEnd` / `WriteEntryBegin`/`WriteEntryEnd` / `WriteEntry`
   （key+leaf value 两个 ValueRef）与对应 ack；JSON 整数 key 用十进制字符串，
   MP 自由 map 不受 struct layout 影响。落地提交 `e477a60`/`74db788`，
   细节见 `2026-12-05-p2-containers-and-allocator.md` §2.2。

9. 元素位置 `ElemKind` 已定（P2-① `2bcff12`）：`NeedElemOrEnd { elem, allow_null }`。

10. 容器型/元素位置 `Option` 析取语义已定：新增 `TokenEvent::Null`、
   `DecodeAction::NeedStructBeginOrNull` / `NeedSeqBeginOrNull` /
   `NeedMapBeginOrNull`（`Option<map>` 用，P2-⑫ `f842fd2`），以及
   `NeedElemOrEnd { kind, allow_null }`（`allow_null=true` 支持
   `Vec<Option<T>>` 元素位置的显式 null）；MP/JSON 产品机均已实现（leaf
   `Option<T>` 仍走 `Value { kind, value: Null }`）。MP `Option<Option<T>>` 的
   `None` vs `Some(None)` 三态仍待定（需要非 nil 的 present-null 表示）。

11. 元素位置的自描述形态 `ElemKind` 新增 `Map` 变体（`Vec<BTreeMap<..>>`
    的元素是自由 map；token 层按普通 map 头 push Map 帧，MP 不受 struct
    layout 影响），与 `Struct` / `Seq` 并列。

仍待定（不属于 v0.2 公共 API 定型范围，但需在对应阶段前解决）：

- `MessageConfig` 未实现组合（`Skip`/`First`/`Last`/`Fixed` 之外的 v1 行为）的
  错误表达；
- 生成物命名 `__DencoDecode{Type}` / `__DencoEncode{Type}` 已定**私有 + RPIT
  隐藏**；改名属性 `#[denco(decoder = "...", encoder = "...")]` 待 derive 宏
  实现时定；
- **输入结束（EOF）的归属**：`TrDecodeMachine::feed` 没有 end-of-input 信号，
  机器无法自行产生 `UnexpectedEof`。v0.2 由格式驱动用公开的错误构造器（如
  `MpMessageDecodeError::new`）合成定位错误；是否给机器增加 `end()`/收尾 API，
  或将驱动错误类型与机器错误分离，需要在 format 产品机推广前定；
- `MpDecodeState` 当前假设「一个状态对应一个 parser」（构造时记录 `start()`），
  复用/重置策略待定。
- MP `Option<Option<T>>` 三态（`None` vs `Some(None)`）在
  `OptionRepr::Null` 下的表示（容器析取已定，三态仍缺非 nil 的 present-null
  表示）。
