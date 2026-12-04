# 复合层公共 API 形状（abs_denco::message）

> **当前结论**：复合层原语、parser/generator trait、错误与配置全部提升到
> `abs_denco::message`；事件只借出 `ValueRef`（不携带 owned 值），用户类型层
> 通过 `TrMessageDecodable` / `TrMessageEncodable` 工厂 trait 提供生成物；公共
> 枚举封闭（新增变体视为 breaking）。本文档记录形状与仍需拍板的点。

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
├── error_.rs       // MessageError
├── decoder_.rs     // TrMessageDecoder
├── encoder_.rs     // TrMessageEncoder
├── decodable_.rs   // TrMessageDecodable（用户类型层入口）
└── encodable_.rs   // TrMessageEncodable（用户类型层入口）
```

- 用户以 `abs_denco::message::{...}` 使用；不在 crate 根做二次全量 re-export，
  避免与 `de`/`en` 名字空间混淆。
- 本模块核心代码不依赖 `alloc`（`ValueRef` 借用；`MessageError` 无分配）。
  用户类型层工厂 trait 也不需要 `alloc`。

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
    SkipValue, // v1 未实现（unknown = Error）；保留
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
- `NeedStructEnd` / `SkipValue` 保留但 v1 不使用：前者若启用会把重复/逆序 key
  降级成 token 层错误；后者需要 token 层通用跳过能力。

## 4. 用户类型层入口（工厂 trait）

format 产品机是泛型于 message 机器的（`MpMessageDecoder<P>`），用户不应该
手写 `__DencoDecode{T}`。因此 derive 在**用户类型**上实现工厂 trait：

```rust
pub trait TrMessageDecodable {
    /// 解码产物；v1 是 `Self`，P3 的借用/arena 形态由它投影。
    type Output;
    /// 生成的解码 parser 状态机。
    type Decoder: TrMessageDecoder<Output = Self::Output>;
    /// 构造语法/配置；format 产品机把同一份 MessageConfig 交给 token 层与它。
    fn new_decoder(config: &MessageConfig) -> Self::Decoder;
}

pub trait TrMessageEncodable {
    /// 生成的编码 generator 状态机；生命周期绑定到被编码值。
    type Encoder<'v>: TrMessageEncoder<'v>
    where
        Self: 'v;
    fn new_encoder<'v>(&'v self, config: &MessageConfig) -> Self::Encoder<'v>;
}
```

- format crate 的产品机只泛型于 `T: TrMessageDecodable` / `T: TrMessageEncodable`；
  构造/使用入口由 format crate 定义（例如 `MpDecoder::<T>::new(config)`）。
- `TAG_WIDTH` 只放在 `TrMessageDecoder` / `TrMessageEncoder` 上；format 侧通过
  `<T::Decoder as TrMessageDecoder>::TAG_WIDTH` 取得，避免用户类型层重复声明。
- **待确认**：这两个 trait 是否引入、名字是否用 `TrMessageDecodable` /
  `TrMessageEncodable`（备选：`TrMessageDecode` / `TrMessageEncode`）。

## 5. 机器 trait

```rust
pub trait TrMessageDecoder {
    type Output;
    const TAG_WIDTH: TagWidth;

    fn start(&self) -> DecodeAction;
    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, MessageError>;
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
  `MessageError` 自身不带偏移（格式错误类型携带 offset）。
- 生成物错误：`MessageError` 是复合层语义错误；format 产品机的错误类型把它
  包装进自己的 `TrDecodeError` 实现。

## 6. 错误类型

```rust
pub enum MessageError {
    UnexpectedToken,
    WrongType,
    UnknownField,
    UnknownVariant,
    DuplicateField,
    MissingField,
    CountMismatch,
}
impl core::error::Error for MessageError {}
impl core::fmt::Display for MessageError { ... }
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

**待确认**：v0.2 是否接受 scratch 方案（备选：直接上消息层 sink，API 更重）。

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

1. 是否引入用户类型层工厂 trait `TrMessageDecodable` / `TrMessageEncodable`
   及其名字。
2. v0.2 的流式/转义落地：token 层 scratch（推荐）还是消息层 sink。
3. `MessageConfig` 是否放 `abs_denco::message`、字段集合是否就是四个策略。
4. 错误类型命名 `MessageError` 是否保留（候选：`TrMessageError`）。
5. 模块名 `message` 是否合适（候选：`msg` / `composite`）。
