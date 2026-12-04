# 复合层公共 API 形状（abs_denco::message）

> **当前结论**：复合层原语、parser/generator trait、错误与配置全部提升到
> `abs_denco::message`；事件只借出 `ValueRef`（不携带 owned 值），v0.2 只定义
> `TrMessageDecoder` / `TrMessageEncoder` 两个机器 trait（不引入用户类型层工厂
> trait，用户入口留 derive 阶段）；流式/转义走 span + scratch；错误名
> `TrMessageError`；公共枚举封闭（新增变体视为 breaking）。

## 1. 背景与约束

- 每个新格式（MP / JSON / 未来 YAML/TOML）都复用同一套复合层原语与 trait；
  格式差异只允许出现在 token 层/产品机。
- 复合层必须 `no_std`（`abs_denco` 是 `#![no_std]` + `extern crate alloc`），
  原语本身不分配、不持有 owned 值。
- derive 生成物是「每类型一个状态机 + 静态子机组合」；生成物出现在用户类型层
  trait 的关联类型上，因此必须 `pub` + `#[doc(hidden)]`。
- 已定决策（见 `2026-12-04-v0.2-design.md` §2.7/§6）：
  - `NeedFieldOrEnd` / `NeedElemOrEnd` 命名析取，禁止动作集合；
  - `count: Option<usize>`（JSON `None`、MP `Some(n)`）；
  - 事件只携带 `ValueRef`，消息层分配；
  - 公共枚举封闭，新增变体视为 breaking（0.x 接受）；
  - 原语提升到 `abs_denco`。

## 2. 模块与导出

```text
abs_denco/src/message/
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

/// 叶子值的语义种类。P1 会扩展标量集合，新增变体视为 breaking。
pub enum TokenKind { U64, String, Bytes, Unit }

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
pub enum ValueRef<'k> {
    U64(u64),
    String(&'k str),
    Bytes(&'k [u8]),
    Null,
}

pub enum TokenEvent<'k> {
    StructBegin { count: Option<usize> }, // JSON None；MP Some(len)
    StructEnd,
    SeqBegin { count: Option<usize> },
    SeqEnd,
    VariantTag(u32),      // MP union
    VariantName(&'k str), // JSON union
    FieldKey(FieldKey<'k>),
    Value { kind: TokenKind, value: ValueRef<'k> },
}

pub enum DecodeAction {
    NeedStructBegin { key_width: TagWidth },
    NeedStructEnd, // v1 不构造；保留给严格校验扩展（理由写入 API 文档）
    NeedSeqBegin,
    NeedSeqEnd,
    NeedVariantTag { tag_width: TagWidth },
    NeedFieldOrEnd,
    NeedElemOrEnd { kind: TokenKind },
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
    VariantTag,
    FieldBegin,
    FieldEnd,
    Field,
    Value,
}
```

约定：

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

## 4. 用户类型层入口（v0.2 暂不引入工厂 trait）

v0.2 只定义两个机器 trait：`TrMessageDecoder` / `TrMessageEncoder`。format 产品机
只泛型于这两个机器：

```rust
pub struct MpMessageDecoder<P: TrMessageDecoder> { /* token 状态 + parser + total */ }
pub struct MpMessageEncoder<'a, 'v, G: TrMessageEncoder<'v>> { /* token 状态 + generator */ }
```

用户如何从用户类型 `T` 得到生成物并构造产品机，**留到 derive 阶段定**，候选：

1. derive 为 `T` 生成 inherent 构造方法（返回 `#[doc(hidden)]` 生成物）；
2. 引入用户类型层工厂 trait（`TrMessageDecodable` / `TrMessageEncodable`）；
3. format crate 提供泛型构造/宏入口。

影响与约束：

- v0.2 的探针与 format crate 测试可以手动 `包装` 生成物（如测试里的
  `SampleDecoder { parser, state }`），但**用户 API 尚未闭环**，derive 前必须定；
- 无论选哪种，生成物都是 `pub` + `#[doc(hidden)]`，且 `TAG_WIDTH` 只放在
  `TrMessageDecoder` / `TrMessageEncoder` 上（format 侧通过
  `<P as TrMessageDecoder>::TAG_WIDTH` 取得）；
- 用户类型层的 allocator/借用投影（§4 之后）也不在 v0.2 决定，等 P2/P3。

用户入口方案待确认：推荐「derive 生成私有 parser/generator + inherent RPIT 方法 +
format crate 泛型 wrapper（`MpDecoder<P>`/`MpEncoder<'v, G>`，解码用 blanket
`TrDecoder<P::Output>`）」，详见 `2026-12-05-derive-user-entry.md`；若采纳，本节
「生成物都是 `pub` + `#[doc(hidden)]`」的假设需改为「私有 + RPIT 隐藏」。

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
  包装进自己的 `TrDecodeError` 实现。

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
  `TrEncodable` / `TrEncodeCtx` / `TrEncodeValue` 及旧宏生成物；建议分两步：
  1. additive 提升 `abs_denco::message` + 探针测试迁入 `mp_denco/tests`、
     `json_denco/tests`；
  2. 删除旧 API 与 `denco_macro` 旧生成路径。
- 现有探针（`probes/pg_probe` 等）是 owned `Value` 形状的历史证据；提升后由
  正式测试替代，`probes/` 按约定整体删除。

## 10. 待拍板清单

已定：

1. **不引入**用户类型层工厂 trait；v0.2 只保留 `TrMessageDecoder` /
   `TrMessageEncoder`，用户入口留 derive 阶段。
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

仍待定（不属于 v0.2 公共 API 定型范围，但需在对应阶段前解决）：

- 用户类型 → 生成物的构造入口（derive 阶段三选一）；
- `MessageConfig` 未实现组合（`Skip`/`First`/`Last`/`Fixed` 之外的 v1 行为）的
  错误表达；
- 生成物命名 `__DencoDecode{Type}` / `__DencoEncode{Type}` 的最终约定；
- **输入结束（EOF）的归属**：`TrDecodeMachine::feed` 没有 end-of-input 信号，
  机器无法自行产生 `UnexpectedEof`。v0.2 由格式驱动用公开的错误构造器（如
  `MpMessageDecodeError::new`）合成定位错误；是否给机器增加 `end()`/收尾 API，
  或将驱动错误类型与机器错误分离，需要在 format 产品机推广前定；
- `MpDecodeState` 当前假设「一个状态对应一个 parser」（构造时记录 `start()`），
  复用/重置策略待定。
- 容器型 `Option` 的析取语义：`NeedStructBegin`/`NeedSeqBegin` 是否接受
  `ValueRef::Null`（或新增 `...OrNull` 动作）；MP `Option<Option<T>>` 三态在
  `OptionRepr::Null` 下的表示。
