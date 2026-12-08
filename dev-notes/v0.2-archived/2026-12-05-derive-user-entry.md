# derive 用户入口：RPIT + format 泛型 wrapper（方案 A）

> **2026-12-08 修订（#14）**：在方案 A 之上新增**用户类型入口 trait**
> `abs_denco::message::TrEncode` / `TrDecode`（方法 `encoder_with_ctx` /
> `decoder_with_ctx`）。它们只统一“构造 parser / generator”，**不改变**本文定稿的
> 私有生成物、状态机、wire 与 format wrapper；`TrDecode` 对 1 allocator 类型经
> provider ctx 覆盖 `A: Default` 与 `A: Clone` 两条路径。因此下文 §1/§2/§3 中
> “不引入用户类型层 trait”的结论应理解为“不恢复 v0.1 的 GAT 工厂 trait +
> visitor 方向”；入口 trait 是 #14 的 additive 例外。详见 issue #14。
>
> **当前结论（已采纳并落地）**：采用方案 A —— derive 生成**私有** parser/generator，
> 在用户类型上生成 inherent 方法返回 `impl TrMessageDecoder<Output = Self>` /
> `impl TrMessageEncoder<'_>`；format crate 提供 `MpDecoder<P>`/`MpEncoder<'v, G>`
> （JSON 同构 `JsonDecoder`/`JsonEncoder`）wrapper，解码 wrapper 用 blanket
> `impl<P: TrMessageDecoder> TrDecoder<P::Output>`，编码 wrapper 用
> `impl<G, T> TrEncoder<T>` 并在调用点给一次 `T` 锚点（用户只写自己的类型）。
> 探针已编译并运行通过；配置重复传递、`TAG_WIDTH` 派生属性、跨 crate RPIT 私有
> 隐藏类型验证为未决项。

## 1. 背景与约束

- 已定：**不引入用户类型层工厂 trait**，v0.2 只保留 `TrMessageDecoder` /
  `TrMessageEncoder` 两个机器 trait（见
  `2026-12-05-message-layer-public-api.md` §4/§10；以及
  `2026-12-04-derive-sans-io.md` 对旧「派生结构体直接持有子 codec」方案的废弃
  结论与 E0276/E0283 教训）。
- 现有 format 产品机只泛型于机器，例如
  `mp_denco::message::MpMessageDecoder<'a, P: TrMessageDecoder>`，且
  `MpDecodeState`/`JsonDecodeState` 由调用方持有：
  `MpMessageDecoder::new(parser, state, config)`。用户入口需要有人持有 state 与
  format 配置，否则用户必须自己命名/持有内部状态。
- derive 生成「每类型一个状态机 + 静态子机组合」；生成物出现在用户类型的
  inherent 方法上。目标：**用户不需要命名生成物**、不新增工厂 trait、保持
  no_std、不改变已定公共原语。
- 目标用户写法（本方案论证后略有调整，见 §3.6）：

  ```rust
  let parser = Sample::denco_decoder(&message_config);   // impl TrMessageDecoder<Output = Sample>
  let mut decoder = mp_denco::message::MpDecoder::new(parser, format_config);
  let sample: Sample = decode::<Sample, _>(&mut decoder, input)?; // TrDecoder<Sample> 由 blanket 提供
  ```

## 2. 候选方案对比

| 方案 | 做法 | 优点 | 缺点 | 结论 |
|---|---|---|---|---|
| **A. RPIT + format 泛型 wrapper** | derive 生成私有 parser/gen + inherent 方法返回 `impl Trait`；format crate 提供 `MpDecoder<P>`/`MpEncoder<'v, G>` wrapper（内含 state/config），并实现 `TrDecoder<P::Output>`/`TrEncoder<T>` | 用户不命名生成物；不添加用户类型层 trait；state/config 由 wrapper 统一持有；解码 `T` 由 `P::Output` 直接确定，无 turbofish；wrapper 可独立测试 | 新增 4 个公共 wrapper 类型；编码侧 `T` 仍需调用点锚点；derive 方法与 format 配置都要传 message 配置（双传风险） | **采纳** |
| B. 公开 type alias | derive 生成 `pub struct __DencoDecodeT`（doc hidden）+ `pub type TDecoder = ...`，用户命名 alias 并手动构造 | 实现最直白；不涉及 blanket/RPIT 推断 | API 面膨胀（每类型 2 alias）；alias 命名冲突/需 `pub use` 路径；用户仍需知道并写 alias 名；`TrDecoder<T>` 的 `T` 仍需自行绑定；与「不命名生成物」目标冲突 | 不采纳（可作内部 fallback） |
| C. 工厂 trait（`TrMessageDecodable`/`TrMessageEncodable`） | 定义用户类型层 trait，derive 实现，用户 `T::decoder()` 泛型构造 | 表面统一 | 与已定「不引入工厂 trait」冲突；trait 需对格式/allocator 泛型，约束爆炸（旧 derive 方案 E0276/E0283 教训）；orphan/一致性/版本兼容风险；收益仅是包装普通构造函数 | 已否决 |
| D. derive 直接生成 format 专用 wrapper | derive 生成 `MpDecodedSample` 等 | 用户少一层 wrapper | derive 必须格式无关（MP/JSON/未来格式共用一套 derive）；等于每格式复制一份宏 | 不可行 |
| A'. 只提供 free fn 构造 wrapper | `MpDecoder::from_parts(parser, state, config)` 等价于 A | 无新类型 | 仍需一个持有 state/config 的类型；free fn 无法简化 | A 的等价形式，无额外收益 |

结论：选 A；B 仅作为 A 失败时的退路保留，C/D 不再考虑。

## 3. 推荐方案细节

### 3.1 生成物命名/可见性

- derive 生成**私有**（不 `pub`、也不 `#[doc(hidden)]`）：
  `__DencoDecode{Type}` / `__DencoEncode{Type}`（名字带内部前缀，derive hygienic
  生成，用户不可命名）。
- 探针验证：私有类型可以出现在 `pub fn ... -> impl Trait` 的 RPIT 返回位置，
  **不触发 `private_interfaces` 警告**（opaque 类型只暴露 trait）。这比此前公共
  API 文档「生成物必须 `pub + #[doc(hidden)]`」的假设更严格/更干净；若采纳方案
  A，需要同步修订该假设（见 §5）。
- 生成位置：与用户类型同模块；derive 属性只用于 schema（字段名/tag/index、
  variant 名/tag、tag width、方法名覆盖）。

### 3.2 inherent 方法约定

```rust
impl Sample {
    /// 构造解码器；`config` 为复合层消息策略（order/unknown/duplicate/option_repr）。
    pub fn denco_decoder(
        config: &abs_denco::message::MessageConfig,
    ) -> impl TrMessageDecoder<Output = Self>;

    /// 构造编码器；`'_` 绑定 `&self` 的借用。
    pub fn denco_encoder(
        &self,
        config: &abs_denco::message::MessageConfig,
    ) -> impl TrMessageEncoder<'_>;
}
```

- 生命周期：encoder 生成物借用 `&self`，RPIT 的 `'_` 由方法签名绑定；调用方
  在 encoder 存活期间不能可变借用同一用户值。
- 命名冲突：默认固定名。若用户类型已有同名 inherent 方法，derive 会报
  E0592/E0201（重复定义）——编译期暴露而不是静默覆盖，可接受。建议 derive
  阶段提供 `#[denco(decoder = "...", encoder = "...")]` 改名属性作为逃生口；
  也可提供 `#[denco(no_decoder)]`/`#[denco(no_encoder)]`。**默认名与是否加覆盖
  属性待拍板。**
- 方法为何接收 `&MessageConfig`：解析策略（order/unknown/duplicate）由生成的
  parser 消费，derive 生成物格式无关、无法从 format config 里读取（否则
  derive 依赖具体 format crate）。

### 3.3 format wrapper（新增用户入口类型）

在 format crate 的 `message` 模块新增（建议路径与现有 raw 机器并列，不重命名
`MpMessageDecoder`/`MpMessageEncoder`，避免 breaking；raw 机器保留给驱动、测试与
高级用法，wrapper 面向用户）：

```rust
// mp_denco::message（JSON 同构：JsonDecoder / JsonEncoder / JsonFormatConfig）
pub struct MpDecoder<P: TrMessageDecoder> {
    parser_: P,
    state_: MpDecodeState,
    config_: MpFormatConfig, // Copy，内部持有
}

impl<P: TrMessageDecoder> MpDecoder<P> {
    pub fn new(parser: P, config: MpFormatConfig) -> Self;
}

impl<P: TrMessageDecoder> TrDecoder<P::Output> for MpDecoder<P> {
    type Error = MpMessageDecodeError;
    type Machine<'a> = MpMessageDecoder<'a, P> where Self: 'a;
    type Output = P::Output;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpMessageDecoder::new(&mut self.parser_, &mut self.state_, &self.config_)
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        let MpDecoder { parser_, state_, config_ } = self;
        match parser_.finish() {
            Ok(output) => Ok(output),
            Err(parser_) => Err(MpDecoder { parser_, state_, config_ }),
        }
    }
}
```

编码 wrapper：

```rust
pub struct MpEncoder<'v, G: TrMessageEncoder<'v>> {
    generator_: G,
    state_: MpEncodeState<'v>,
    config_: MpFormatConfig,
}

impl<'v, G: TrMessageEncoder<'v>> MpEncoder<'v, G> {
    pub fn new(generator: G, config: MpFormatConfig) -> Self;
}

impl<'v, G, T> TrEncoder<T> for MpEncoder<'v, G>
where
    G: TrMessageEncoder<'v>,
{
    type Error = MpEncodeError;
    type Machine<'a> = MpMessageEncoder<'a, 'v, G> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        MpMessageEncoder::new(&mut self.generator_, &mut self.state_, &self.config_)
    }
}
```

关键点（探针已验证）：

- 解码 `impl<P: TrMessageDecoder> TrDecoder<P::Output>` 的 blanket **合法且可用**：
  `T` 不是 impl 参数；`P::Output: Borrow<P::Output>` 由反射 blanket impl 满足；
  用户代码不需要写 `TrDecoder<Sample>` 的 turbofish。
- 编码 `impl<G, T> TrEncoder<T> for MpEncoder<'v, G>`：`T` 只出现在 trait ref，
  **不触发 E0207**（反例探针确认），因此 wrapper 不必携带 `PhantomData<T>`；
  但 `machine()` 的 trait 选择需要调用点有 `T` 锚点（典型 driver 本身以 `T` 为
  泛型实参，如 `encode::<Sample>(&mut encoder, ...)`，用户只写自己的类型一次）。
- 配置按值存储（`MpFormatConfig`/`JsonFormatConfig` 均 `Copy`），machine 从
  `&self.config_` 取引用，GAT 生命周期与 `&mut self` 对齐。

### 3.4 config 传递（待优化点）

format config 本身已含 message config（MP：
`MpFormatConfig { layout, message }`；JSON：`JsonFormatConfig { message }`）。
但 parser 方法还需要 `&MessageConfig`，因此会出现两份配置。推荐写法：

```rust
let message_config = MessageConfig {
    order: OrderPolicy::Any,
    unknown: UnknownPolicy::Error,
    duplicate: DuplicatePolicy::Error,
    option_repr: OptionRepr::Absent,
};
let format_config = mp_denco::message::MpFormatConfig::new(MpStructLayout::MapTag, message_config);
let parser = Sample::denco_decoder(&format_config.message); // 同一份 message config
let mut decoder = mp_denco::message::MpDecoder::new(parser, format_config);
```

双传风险：若两处传给不同的 `MessageConfig`，token 层（`option_repr` 等）与
parser（order/unknown/duplicate）会不一致。可选缓解（均需 derive/wrapper API
决策，未定）：

- 约定文档 + 示例固定从 `format_config.message` 取；
- format wrapper 构造函数只接收 `format_config`，derive 方法改为
  `denco_decoder(&MessageConfig)` 无法去掉；除非未来给 `TrMessageDecoder` 加
  「读取配置」的关联 const（改公共 trait，不在本阶段）；
- derive 属性提供 `#[denco(config = "format_config.message")]` 之类语法糖（宏
  展开后还是两次借用，只是少写）。

### 3.5 `TAG_WIDTH` 的来源

`TrMessageDecoder`/`TrMessageEncoder` 的 `TAG_WIDTH` 由生成的 parser/generator
提供，而 derive 是格式无关的：MP `MapTag` 布局用 u16/u32，JSON 完全忽略。
建议 derive 属性 `#[denco(tag_width = "u16")]`（默认 `u16`），需要 u32 的用户显式
标注。是否把 tag width 放进 `MessageConfig`（它更像 MP layout 选项而非消息语义）
是未决问题，不在本方案强行改动。

### 3.6 用户使用示例

```rust
// 解码：driver 泛型签名（示意；真实驱动来自各 format crate 的 sans-io driver）
fn decode<T, D: TrDecoder<T, Output = T>>(decoder: &mut D, input: &[u8]) -> Result<T, D::Error>;

let parser = Sample::denco_decoder(&format_config.message);
let mut decoder = mp_denco::message::MpDecoder::new(parser, format_config);
let sample: Sample = decode(&mut decoder, input)?; // 不需要 TrDecoder 的 turbofish

// 编码：
fn encode<T, E: TrEncoder<T>>(encoder: &mut E) -> Result<Vec<u8>, E::Error>;

let generator = sample.denco_encoder(&format_config.message);
let mut encoder = mp_denco::message::MpEncoder::new(generator, format_config);
let bytes = encode::<Sample, _>(&mut encoder)?; // 只写自己的类型一次
```

1 字节窗口由 format 产品机内部的 state 处理：用户把整个 `input`/输出缓冲交给
driver 即可，driver 用 `machine()` 得到的 `TrDecodeMachine`/`TrEncodeMachine`
按窗口推进；wrapper 本身不感知窗口。

### 3.7 子机/枚举/字段 key 形态

- 生成的 struct parser 应同时接受 `FieldKey::Tag`（MP MapTag）、
  `FieldKey::Name`（JSON / MP MapName）与 `FieldKey::Index`（MP Array 位置布局）；
  derive 属性同时给出 name/tag/index 三种 schema（与 MP Phase 1/2、JSON Phase B
  的测试 parser 写法一致）。
- 生成的 enum parser 用 A 风格静态子机（`Option<子 parser>`），父机拦截子机
  `Done` 并 `finish()` 取回输出；同时接受 `VariantTag`（MP）与
  `VariantName`（JSON）两种事件，按 derive 属性的 variant 名/tag 匹配。
- 生成器对应地产生 `WriteField`/`WriteFieldBegin`、`WriteVariantTag`（MP 用
  tag/width，JSON 用 name；动作本身已同时携带）。

### 3.8 与 P3（借用/arena/投影）的扩展点

- 编码：`impl TrMessageEncoder<'v>` 的生命周期来自 `&'v self`；`MpEncoder<'v, G>`
  保持 G 泛型即可承载未来「借用输入 + 流式输出」的 generator，不需要改 wrapper
  形状。
- 解码：v0.2 用户类型输出 owned，`P::Output = T`（`Borrow<T>` 由反射满足）。
  P3 零拷贝输出（如 `&'a str`）的 `P::Output` 是借用的值、`T` 仍是用户类型：
  届时需要 `MpBorrowingDecoder<P, T>`（或给 `MpDecoder<P, T>` 加第二参数并约束
  `P::Output: Borrow<T>`），本方案不阻碍，但必须新增 wrapper 类型。
- allocator（2026-12-05 拍板，见 `2026-12-05-p2-containers-and-allocator.md`
  §4.5）：入口放 **parser 侧**——`Sample::denco_decoder_in(&alloc, config)`
  （借用输出为 `denco_decoder_in(&'a Arena, config)`；allocator 泛型为
  `denco_decoder_in(alloc, config)`）。**保留**现有 `denco_decoder(config)`
  兼容入口（依赖 `A: Default`），`denco_decoder_in` 用
  `A: Allocator + Clone`；format wrapper 形状不变（`MpDecoder::new` 收
  parser），不新增 `new_in`。零拷贝输入借用（`TrBorrowingMessageDecoder<'buf>`
  或 `MpBorrowingDecoder<P, T>`）留后续阶段，P3 第一阶段的 `&'a str` /
  `&'a [T]` 用 arena 拷贝实现。

## 4. 探针验证（`.tmp`，不提交）

- 环境：`rustc 1.101.0-nightly (4ebd25825 2026-10-15)`、
  `cargo 1.101.0-nightly (3960fa69b 2026-10-12)`；edition 2024；只依赖
  `abs_denco`（path `../../../abs_denco`）。
- `cd .tmp/derive_probe/user_entry_probe && cargo check --offline`：通过（exit 0）。
- `cargo run --offline`：通过，输出
  `user_entry_probe OK: decode=Sample { id_: 7 } encode=[123, 55, 125]`
  （`[123, 55, 125]` 即 `{7}`，假 format 只做 '{' + 数字 + '}'）。

探针验证矩阵：

| 验证点 | 结果 |
|---|---|
| 私有生成物 + pub inherent RPIT 返回 `impl TrMessageDecoder<Output = Self>` | ✅ 编译通过，无 `private_interfaces` 警告 |
| 用户把 opaque parser 传给 `MpDecoder<P>` 泛型 wrapper（不命名生成物） | ✅ 通过 |
| blanket `impl<P: TrMessageDecoder> TrDecoder<P::Output>` | ✅ 编译通过；解码 driver 不需要 `TrDecoder<T>` turbofish |
| `let sample: Sample = decode(&mut decoder, ...)` 由 `P::Output` 推断 | ✅ 通过 |
| `impl<G, T> TrEncoder<T> for MpEncoder<'v, G>`（wrapper 不带 `T`） | ✅ 编译通过（`T` 在 trait ref 中，不触发 E0207；反例 crate `unconstrained_probe` 也通过，确认此前对 E0207 的担心不成立） |
| 编码无 `T` 锚点 `encode(&mut encoder)` | ❌ E0282 `type annotations needed`（需要 `encode::<Sample>` 或类型标注；符合预期） |
| 编码带 `T` 锚点 `encode::<_, Sample>(&mut encoder)` | ✅ 通过 |

跨 crate 验证（2026-12-05 补做）：`.tmp/derive_probe/user_entry_dual/`
（workspace：`format_api` / `user_api` / `app`，只依赖 `abs_denco`）中，
`user_api` 私有生成物经 inherent RPIT 暴露给 `app`，`app` 把它交给
`format_api::WrapperDec<P>`；`cargo run --offline` exit 0，输出
`user_entry_dual OK: decode=Sample { id_: 7 } encode=[123, 55, 125]`，无
`private_interfaces`/E0207/推断错误 → **跨 crate 私有 RPIT 隐藏类型成立**。

真实 mp/json 产品机经 wrapper 的 1 字节 sync + 真实 async 往返已由
`mp_denco/tests/message_mp_.rs` 与 `json_denco/tests/message_json_.rs` 的
`user_entry_decode_roundtrip_` / `user_entry_encode_matches_raw_` 覆盖
（模拟 derive 输出 + 真实 wrapper）。

## 5. 后果与未决（2026-12-05 落地后更新）

**已定/已验证**（方案 A 已确认并落地 format wrapper 与测试）：

- 跨 crate 私有 RPIT 隐藏类型：**已验证**。双 crate 探针
  `.tmp/derive_probe/user_entry_dual/`（`format_api` / `user_api` / `app`）中，
  `user_api` 的私有 parser/generator 藏在 inherent RPIT 后，`app` 把它交给
  `format_api::WrapperDec<P>` 并跑通；`cargo run --offline` exit 0，输出
  `user_entry_dual OK: decode=Sample { id_: 7 } encode=[123, 55, 125]`，无
  `private_interfaces`/E0207 问题。
- 方案确认：采纳 A（RPIT + format 泛型 wrapper）。
- 方法名：`denco_decoder`/`denco_encoder`；重名即编译错误，derive 属性
  `#[denco(decoder = "...", encoder = "...")]` 作为改名逃生口（derive 阶段实现）。
- wrapper 名/落点：`mp_denco::message::{MpDecoder, MpEncoder}`、
  `json_denco::message::{JsonDecoder, JsonEncoder}`；raw 机器保留不重命名。
- config 双参约定：parser/encoder 收 `&MessageConfig`，推荐传
  `&format_config.message`；format wrapper 收 `format config`。
- `TAG_WIDTH`：derive 属性 `#[denco(tag_width = "u16")]`（默认 u16）。
- 编码侧 `impl<G, T> TrEncoder<T> for MpEncoder<'v, G>` 合法（无 E0207）；
  无 `T` 锚点会 E0282，需 driver 调用点给一次 `T`。

采纳后的后果：

- format crate 新增 4 个公共 wrapper 类型（MP/JSON 各 Decoder/Encoder）；raw
  机器保留，公共面变大但职责清晰（raw = 驱动/测试；wrapper = 用户入口）。
- derive 提供 2 个默认 inherent 方法名；用户类型若已有同名方法会编译失败。
- 生成物从「`pub` + `#[doc(hidden)]`」改为「私有 + RPIT 隐藏」，需要同步修订
  `2026-12-05-message-layer-public-api.md` §1/§4 的假设（该文档写入时未考虑
  RPIT 可以隐藏私有类型）。
- 编码侧要求用户/驱动在调用点写一次 `T`（`encode::<Sample>` 或等价标注）；
  解码侧不需要。
- `try_into_output` 的 `Err(Self)` 里包含 opaque parser 类型：用户无法命名该
  错误类型，只能忽略/原样重试（正常 Success 后不会失败，影响很小；如需友好
  错误可后续加 `finish()` 便利方法）。

仍待定：

1. **P3 借用输出**：届时需要第二个 wrapper（`MpBorrowingDecoder<P, T>`）还是给
   现有 wrapper 加 `T` 参数（后者对编码无影响，对解码会增加一次类型参数）；本
   方案不阻碍。
2. **derive 宏属性细节**：`#[denco(decoder = "...")]`/`#[denco(tag_width = "u32")]`
   等属性的精确语法与默认值（方案已定方向，宏实现阶段定稿）。
3. **`TAG_WIDTH` 是否最终移入配置**：当前用 derive 属性；若未来 `MessageConfig`
   或 format config 需要统一表达 tag width，可再评估（不影响 wrapper 形状）。
4. **编码驱动 `T` 锚点**：是否在某个 driver helper 层提供更顺手的入口
   （如 `encode_as::<Sample>(&mut encoder)` 宏/函数）；属 driver API 设计，
   当前用 `encode::<Sample>` 已可用。

## 附：探针文件（`.tmp`，被 `.gitignore` 忽略，不提交）

- `.tmp/derive_probe/user_entry_probe/{Cargo.toml, src/main.rs}`：主探针（本方案）。
- `.tmp/derive_probe/unconstrained_probe/{Cargo.toml, src/main.rs}`：反例探针
  （验证 `impl<G, T> TrEncoder<T> for W<G>` 不触发 E0207）。

## 6. 实现后回填（2026-12-05 落地；提交 `138b1b2`/`03b0da8`/`04a8a28`）

最终形态与文档中的方案 A 一致，细节如下（新增决策在实现中定稿）：

### 6.1 生成物与方法

- 生成物：私有 `__DencoDecode{Type}` / `__DencoEncode{Type}`，只出现在 inherent
  入口的 RPIT 返回位置；不 `pub`、不 `#[doc(hidden)]`，跨 crate/跨模块无需命名。
- 入口：默认 `denco_decoder(&MessageConfig)` / `denco_encoder(&MessageConfig)`；
  可通过 `#[denco(decoder = "...")]` / `#[denco(encoder = "...")]` 改名。
  **未实现** `no_decoder`/`no_encoder`：需要只生成单方向时，可只 derive 对应
  的 `Encode`/`Decode`（两个派生宏相互独立），因此暂不需要额外属性。
- `TAG_WIDTH`：类型级 `#[denco(tag_width = "u16" | "u32")]`，**默认 `u16`**
  （与旧 derive 文档的 u32 默认不同；本仓库 v0.2 以提示词/`scalar-type-set`
  的 u16 默认定稿）。
- 配置传递：沿用 §3.4「格式 wrapper 收 format config、入口收
  `&format_config.message`」约定，双传风险用文档约束。

### 6.2 嵌套类型的生成形状（比原设计更具体）

原设计只说「父机静态持有 `Option<子机>`」。实现中发现子机类型是 RPIT 的
opaque 类型，父机无法命名，因此改为：

- 生成的父 parser/generator 对子机类型**泛型**：
  `struct __DencoDecodeOuter<__C0: TrMessageDecoder<Output = Inner0>, ...>`；
- 构造入口处直接传 `<Inner0>::denco_decoder(config)`（opaque 类型由类型推断填充
  泛型参数），因此无需命名子机、也没有 `dyn`/堆分配；
- 子机始终在入口处按字段/variant 静态构造，父机用 `Option<子机>` 槽持有；
  子机返回 `Done` 时父机 `finish()` 取 `Output` 并继续自己的收尾；编码侧
  `ack` 按当前活跃子机路由（父机自身是 eager 状态机，`ack` 只用于子机路由）；
- 同一类型在多个字段/variant 出现时各自一个泛型参数，编译器会统一同一
  opaque 类型；enum 中不匹配的 variant 用 `match` 构造 `Option<G>`，`None`
  分支由 `Some` 分支推断类型。

### 6.3 支持范围与限制（对外承诺）

> **2026-12-06 P3-5 更新**：借用输出已从「仅顶层 struct 字段」扩展到容器元素、
> 数组元素、`Box`/`Rc`/`Arc` 包装内部与 enum payload（含 `&'a [Inner]`），以及
> enum payload 的固定数组/owned 切片（leaf 元素）；能力边界与因果见
> `2026-12-01-v0.2-sans-io-and-allocator.md` §8.7。下方「暂不支持」列表中与
> 借用相关的旧条目已被该节取代。

- 支持：具名 struct；enum 的 unit/newtype/tuple/struct variant；
  struct 字段、enum newtype payload、tuple 元素、struct variant 字段为另一个
  已派生用户类型（嵌套深度不限，已测两层与跨模块）。
- 支持（P2 起）：
  - 用户类型允许**生命周期泛型参数**（仍拒绝类型/const 参数）；生成物把
    生命周期转发到私有 parser/generator 与入口方法（RPIT 使用精确捕获）；
  - `[T; N]` 定长数组字段（元素为 leaf；`N` 须为整数字面量；解码要求 MP
    count 恰为 N，元素缺失按 `Default` 兜底但正常情况下必满）；
  - `&[T]` / `&mut [T]` 字段的**编码**（元素为 leaf，复用 Vec 的序列写出）；
    `&[u8]`/`&mut [u8]` 映射 Bytes；解码属 P3 arena/借用输出；
  - owned 切片容器 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>`（元素 leaf，
    `T = u8` 映射 Bytes）；解码用 `A::default()`（P2 假设）重建容器。
  - `Option<用户类型>` 字段：父机在字段位置调用子机 `start()`，把返回的 begin
    动作改写为 `NeedStructBeginOrNull`/`NeedSeqBeginOrNull`；显式 null 解为
    `None`（容器位置 null 走 `TokenEvent::Null`），容器解为 `Some`；编码侧
    `None` 按 Absent 省略或按 Null 写 null。struct 字段与 struct variant 字段
    均支持（实现见 `2026-12-05-p2-containers-and-allocator.md` §3）。
  - `Vec<用户类型>` / `Vec<Option<用户类型>>`：P2c（ElemKind + 每元素子机，含
    元素位置容器 null）。
- 暂不支持（编译期明确报错或文档化，2026-12-06 P3-5 更新）：
  - 借用输出的剩余边界：map value 位置的借用；借用容器（`Vec<&'a str>` 作为
    容器元素/payload，即「每元素一份借用容器」）；`Option<容器>` payload；
    `[Inner; N]` / `Box<[Inner]>`（用户类型元素的数组/owned 切片）；
    借用 `BTreeSet` 等集合；
  - 内层容器显式 allocator（`Vec<Vec<T, A>>` 等，P3-5d 残留；结论已定、未落地，
    见 `2026-12-05-p2-containers-and-allocator.md` §4.5）；
  - `Output = &'a mut T` 原地构造（P4 候选，见
    `2026-12-01-v0.2-sans-io-and-allocator.md` §8.7 A4）；
  - 三层及以上嵌套容器（`Vec<Vec<Vec<T>>>`）；
  - `Option<[T; N]>`；
  - 类型/const 泛型参数（只允许生命周期参数）；
  - tuple variant 元素为 `Vec`（newtype/tuple payload 的固定数组/owned 切片
    仅在 leaf 元素时支持）；
  - 泛型用户类型、tuple struct、union、字段数 > 64（seen 位图）。
- 字段类型识别基于**路径最后一段**：`String` 必须写成路径末段为 `String`
  的类型；`use abs_str::String as Alias` 这种别名在宏看来不是 `String`
  （宏没有类型解析能力）。
- 位置布局（MP `Array`）+ `OptionRepr::Absent` 且存在 `None` 可选字段时，wire
  位置会错位；位置布局要求 `OptionRepr::Null`（或全部字段为 Required），
  与 §4.2 的 HolePolicy 未决项一致。

### 6.4 仍未做

- `skip_default`（`skip_serializing_if` 对应物）、`rename_all`、
  `#[denco(with = ...)]` 等 serde 对齐属性属 P5；
- 泛型用户类型、allocator 参数化的字段类型属 P2/P3；
- 旧的用户类型层 `TrDecodable`/`TrEncodable` API 与 `two_layer_*` 测试尚未删除
  （迁移阶段，不阻塞 v0.2 新路径）。
