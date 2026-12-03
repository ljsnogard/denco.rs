# 格式无关的 sans-io 用户类型 derive（第一轮决策）

**结论（2026-12-04）**：derive 宏命名为 `Encode` / `Decode`，生成的是**格式无关**的
用户类型层 Encoder/Decoder 对象，以及类型级的 `TrEncodable` / `TrDecodable`
构造 impl。格式差异全部由格式 crate 实现的上下文 `TrEncodeCtx` / `TrDecodeCtx`
提供：结构体 token 机器、字段值工厂、错误重定位。字段值工厂按字段类型索引
（`TrEncodeValue<T>` / `TrDecodeValue<T>`）。本轮只做 owned 输出，字段类型闭集为
`u64` / `abs_str::String<Global>` / `Vec<u8, Global>`；JSON 与 MP 都要跑通同步
1 字节窗口与异步驱动；derive 宏放在最后一步，先用等价手写实现验证形状。

---

## 1. 背景与必须保持的边界

derive 不能知道 JSON / MP，这一点与 serde 一致。当前 `abs_denco` 的基础 trait
`TrEncoder<T>` / `TrDecoder<T>` 是「面向驱动的单值对象」：

- `TrEncoder<T>::machine(&mut self)` 只返回 machine，没有格式上下文参数；
- `TrDecoder<T>` 有 `Output: Borrow<T>` 与一次性 `try_into_output`；
- 组合层（如现有 `VecU64Encoder` / `VecU64Decoder`）靠自己持有具体格式的子对象，
  因而天然绑死一个格式。

用户类型 derive 需要的是：父状态机在不知道具体格式类型的前提下，为每个字段取得
一个子 Encoder/Decoder，并在多次 `feed` 之间持有它。由此得到三个硬约束：

1. 子对象类型必须可命名。不能用 `impl Trait` 返回值，也不能 `dyn`——`Machine<'a>`
   是 GAT，已有 E0038 记录；且子对象要跨 `feed` 存活，不能是临时借用。
2. 格式 crate 不能为未知用户类型实现 `TrEncoder<Sample>`（孤儿规则），所以派生
   对象只能泛型于「格式上下文」，由用户把具体上下文传进来。
3. 错误重定位必须由格式侧提供。现有 `JsonEncodeError::rebase_` /
   `MpDecodeError::rebase_` 是 `pub(crate)`，derive 在用户 crate 里调不到；不能靠
   父机自己拼错误。

## 2. 候选方案与探针结果

提示词列出的三个方向：

1. Packer/Reformer 作为 `TrEncoder<T>` / `TrDecoder<T>` 的 subtrait，附带子对象工厂；
2. 独立的类型层/值层 trait，由格式 crate 实现，derive 只引用它们；
3. 给基础 trait 增加最小工厂 trait。

**决策：采用第 2 个方向的变体**，理由：

- 工厂必须知道「字段类型 → 子对象类型」，这是一次按类型索引的投影；放在
  `TrEncoder<T>` 的方法上需要 HKT 或 dyn，已由约束 1 排除。
- 第 3 个方向会污染基础 trait，而且仍解决不了字段类型索引问题。
- 第 2 个方向可以让「值层工厂」由格式 crate 实现，把格式类型完全挡在 derive 之外。

三个不提交的编译探针（`.tmp/derive_probe/`，被 gitignore）验证了形状：

| 探针 | 内容 | 结果 |
| --- | --- | --- |
| `shape_probe.rs` | 手写三字段 `Sample` 的 Encoder/Decoder + 人造格式 + 1 字节窗口 + sync 往返 + 错误 rebase | 编译运行通过；错误 `sum` 精确指向坏字节 |
| `value_trait_probe.rs` | 上下文用 `TrEncodeValue<T>` / `TrDecodeValue<T>` 按字段类型提供子对象 | 编译通过 |
| `gat_bound_probe.rs` | 只把字段约束写在生成的 impl / GAT 上 | 失败 E0276：impl 不能比 trait 声明更严格 |

E0276 是这轮最重要的负面结论：**字段类型支持集合必须出现在 trait 的声明里**，
不能只写在 derive 生成物中。因此 `TrEncodeCtx` / `TrDecodeCtx` 用 where 子句列出
本轮支持的字段类型；新增字段类型要改这个公共 trait，这是一个有意选择的闭集。

## 3. 决策：trait 形状

### 3.1 编码方向

```rust
// abs_denco::en

/// 字段值工厂：把某个字段类型映射为格式相关的子 Encoder。
pub trait TrEncodeValue<T: ?Sized, E: TrEncodeError> {
    type Encoder<'v>: TrEncoder<T, Error = E>
    where
        T: 'v;
    fn encode<'v>(&self, value: &'v T) -> Self::Encoder<'v>;
}

/// 用户类型层：为 `Self` 构造格式无关的 Encoder 对象。
pub trait TrEncodable: Sized {
    type Encoder<'v, C: TrEncodeCtx>: TrEncoder<Self>
    where
        Self: 'v;
    fn encode<'v, C: TrEncodeCtx>(value: &'v Self, ctx: C) -> Self::Encoder<'v, C>;
}

/// 格式上下文：结构体 token + 字段值工厂 + 错误重定位。
pub trait TrEncodeCtx: Sized
where
    Self: TrEncodeValue<u64, <Self as TrEncodeCtx>::Error>
        + TrEncodeValue<abs_str::String<Global>, <Self as TrEncodeCtx>::Error>
        + TrEncodeValue<Vec<u8, Global>, <Self as TrEncodeCtx>::Error>,
{
    type Error: TrEncodeError;

    /// 结构体头部 token，可跨多次 `feed` 续写。
    type BeginStruct: TrEncodeMachine<Error = Self::Error>;
    fn begin_struct(&self, fields: usize) -> Self::BeginStruct;

    /// 字段头 token（JSON 的 `, "name":`；MP 位置模式为空）。
    type FieldHead: TrEncodeMachine<Error = Self::Error>;
    fn field_head(&self, index: usize, name: &'static str) -> Self::FieldHead;

    /// 结构体尾部 token。
    type EndStruct: TrEncodeMachine<Error = Self::Error>;
    fn end_struct(&self) -> Self::EndStruct;

    /// 嵌套用户类型时创建独立上下文（复制配置、清空 token 状态）。
    fn sub_ctx(&self) -> Self;

    /// 把子 machine 的错误重定位到父输出坐标。
    fn rebase_encode(
        &self,
        err: Self::Error,
        parent_written: usize,
        parent_sum: usize,
    ) -> Self::Error;
}
```

### 3.2 解码方向

```rust
// abs_denco::de

pub trait TrDecodeValue<T: Sized, E: TrDecodeError> {
    /// `Output` 恰为字段类型，父机不需要做字段值转换。
    type Decoder: TrDecoder<T, Error = E, Output = T>;
    fn decode(&self) -> Self::Decoder;
}

pub trait TrDecodable: Sized {
    type Decoder<C: TrDecodeCtx>: TrDecoder<Self>;
    fn decode<C: TrDecodeCtx>(ctx: C) -> Self::Decoder<C>;
}

pub trait TrDecodeCtx: Sized
where
    Self: TrDecodeValue<u64, <Self as TrDecodeCtx>::Error>
        + TrDecodeValue<abs_str::String<Global>, <Self as TrDecodeCtx>::Error>
        + TrDecodeValue<Vec<u8, Global>, <Self as TrDecodeCtx>::Error>,
{
    type Error: TrDecodeError;

    type BeginStruct: TrDecodeMachine<Error = Self::Error>;
    fn begin_struct(&self, fields: usize) -> Self::BeginStruct;

    type FieldHead: TrDecodeMachine<Error = Self::Error>;
    fn field_head(&self, index: usize, name: &'static str) -> Self::FieldHead;

    type EndStruct: TrDecodeMachine<Error = Self::Error>;
    fn end_struct(&self) -> Self::EndStruct;

    fn sub_ctx(&self) -> Self;

    fn rebase_decode(
        &self,
        err: Self::Error,
        parent_read: usize,
        parent_sum: usize,
    ) -> Self::Error;
}
```

### 3.3 命名对照

| 概念 | 代码名 |
| --- | --- |
| derive 宏 | `#[derive(Encode, Decode)]` |
| 用户类型层（编码） | `TrEncodable` / `TrDecodable` |
| 格式上下文 | `TrEncodeCtx` / `TrDecodeCtx` |
| 字段值工厂 | `TrEncodeValue<T>` / `TrDecodeValue<T>` |
| 生成对象 | `__DencoEncodeSample` / `__DencoDecodeSample`（`#[doc(hidden)]`） |
| JSON 上下文 | `JsonEncodeCtx` / `JsonDecodeCtx` |
| MP 上下文 | `MpEncodeCtx` / `MpDecodeCtx` |
| 错误重定位方法 | `rebase_encode` / `rebase_decode` |

不把 Packer / Reformer 写进代码；它们只是概念名。

## 4. 子对象构造与时序

编码根对象：

```text
Sample::encode(&sample, JsonEncodeCtx::new())
  -> __DencoEncodeSample<'v, C>
       ├─ value: &'v Sample
       ├─ ctx: C（只含配置；token 状态在各 token machine 内）
       ├─ 每个字段一个 Option<子 Encoder> 槽，懒创建
       └─ machine() -> __DencoEncodeSampleMachine<'a, 'v, C>

feed(tx):
  Begin     -> ctx.begin_struct(3)          // token machine
  Head(i)   -> ctx.field_head(i, "id")      // token machine
  Value(i)  -> 子 Encoder.machine().feed()  // 子对象跨 feed 存活
  End       -> ctx.end_struct()             // token machine
  错误      -> ctx.rebase_encode(err, written, total + written)
  needed    -> token 阶段给 1；子对象阶段给 0（不确定）
```

解码根对象同理：`Sample::decode(JsonDecodeCtx::new())`，字段子 Decoder 完成后
`try_into_output()` 直接得到字段类型（`Output = T`），存入字段槽；`End` 成功后
组装 `Sample`。中途失败时已构造的槽自然 drop。

关键点：

- 每个 token machine 和每个子对象都持有自己的 format 状态，父子 token 状态互不
  覆盖（沿用现有 `VecU64Encoder` 的「父持子对象」模式）。
- token machine 本身就是 `TrEncodeMachine` / `TrDecodeMachine`，父机直接 `feed`；
  子对象是 Encoder/Decoder，父机每次 `feed` 调用 `.machine()` 后再推进。
- 子对象在字段开始时创建，字段完成后立即 drop；同一时刻只有一个字段活跃。
- 变长 token（JSON 字段名、MP 长度头）必须支持 1 字节窗口；状态机不能假设
  `tx.len()` 足够。

## 5. 生成代码结构

命名结构体 `Sample { id: u64, name: abs_str::String<Global>, data: Vec<u8, Global> }`：

```rust
#[doc(hidden)]
pub struct __DencoEncodeSample<'v, C: TrEncodeCtx> {
    value_: &'v Sample,
    ctx_: C,
    stage_: __DencoEncodeSampleStage,
    id_: Option<<C as TrEncodeValue<u64, C::Error>>::Encoder<'v>>,
    name_: Option<<C as TrEncodeValue<abs_str::String<Global>, C::Error>>::Encoder<'v>>,
    data_: Option<<C as TrEncodeValue<Vec<u8, Global>, C::Error>>::Encoder<'v>>,
    begin_: Option<C::BeginStruct>,
    head_: Option<C::FieldHead>,
    end_: Option<C::EndStruct>,
    total_: usize,
}

#[doc(hidden)]
enum __DencoEncodeSampleStage {
    Begin,
    Head(usize),
    Value(usize),
    End,
    Done,
}

impl TrEncoder<Sample> for __DencoEncodeSample<'_, C> { /* Machine = ...Machine */ }
impl TrEncodable for Sample {
    type Encoder<'v, C: TrEncodeCtx> = __DencoEncodeSample<'v, C> where Self: 'v;
    fn encode<'v, C: TrEncodeCtx>(value: &'v Self, ctx: C) -> Self::Encoder<'v, C> { ... }
}
```

解码侧生成 `__DencoDecodeSample<C>`，字段槽是 `Option<FieldTy>`，子 Decoder 槽是
`Option<<C as TrDecodeValue<FieldTy, C::Error>>::Decoder>`；`End` 后 `try_into_output`
组装结构体，任何槽缺失时返回 `Err(self)`。

生成物必须是 `pub`（可加 `#[doc(hidden)]`）：它们出现在 `TrEncodable::Encoder` /
`TrDecodable::Decoder` 的关联类型上，私有类型会触发 E0446。

## 6. 输出所有权（本轮）

- 只做 owned：字段类型是 `u64`、`abs_str::String<Global>`、`Vec<u8, Global>`。
  其中 `Vec<u8, Global>` 就是默认 allocator 的 `Vec<u8>`，用户可以照常写 `Vec<u8>`；
  `String` 不能用标准库 `String`，必须用 `abs_str::String<Global>`。
- `TrDecodeValue<T>` 的 `Decoder: TrDecoder<T, Output = T>` 让父机零转换；格式
  crate 为 `abs_str::String<A>` / `Vec<u8, A>` 增加 `TrEncoder<T>` /
  `TrDecoder<T>` 的 trivial impl（与现有 `TrDecoder<str>` / `TrDecoder<[u8]>` 并存，
  `Output` 都是同一个值）。
- 这意味着 `abs_denco` 要无条件依赖 `abs_str`（`default-features = false,
  features = ["str_alloc"]`）并使用 `alloc`；这是本轮对 abs_denco 依赖面的唯一
  新增。
- arena handle、borrowing、混合输出都不在本轮；它们需要用户类型层的 allocator
  投影，单独讨论。`enum` / `Option` / 泛型 / 未知字段跳过也不在本轮。

## 7. 格式 crate 的适配点

| 适配项 | JSON | MP |
| --- | --- | --- |
| `begin_struct` | 写/读 `{` / `}` 对 | 第一版只做位置模式：写/读 array 头，并校验条目数 == 字段数 |
| `field_head` | 写/读 `, "name":`，解码校验名字 | 位置模式：0 字节的 no-op token |
| `u64` | 现有 `U64Encoder` / `U64Decoder` | 现有 `U64Encoder` / `U64Decoder` |
| `abs_str::String<Global>` | 现有 `StrEncoder` / `StrDecoder` + trivial `TrEncoder<T>`/`TrDecoder<T>` impl | 同左 |
| `Vec<u8, Global>` | 现有 `BytesEncoder` / `BytesDecoder` + trivial impl | 同左 |
| rebase | 调 `JsonEncodeError::rebase_` / `JsonDecodeError::rebase_` | 调 `MpEncodeError::rebase_` / `MpDecodeError::rebase_` |

JSON 字段名只处理 UTF-8 标识符，不做 `\uXXXX` 转义；MP 位置模式由
`MpEncodeCtx::positional()` / `MpEncodeCtx::named()`（解码侧对应）选择。JSON 解码
按固定字段顺序校验名字，不做按名匹配/跳过未知字段。

## 8. 后果

- `abs_denco` 新增公共项：`en::{TrEncodable, TrEncodeCtx, TrEncodeValue}`、
  `de::{TrDecodable, TrDecodeCtx, TrDecodeValue}`；现有基础 trait 不改。
- 每个格式 crate 新增上下文类型与结构体 token machine（token machine 需要
  `pub` 才能出现在关联类型上，用 `#[doc(hidden)]` 隐藏）。
- derive 生成物按字段数线性增长；每个字段一个 Option 槽 + 一个 stage 分支，
  没有递归 Visitor，也没有运行时分配。
- 字段类型集合是闭集；新增类型要同时改 `TrEncodeCtx` / `TrDecodeCtx` 的 where
  子句和格式 crate 的工厂 impl。

## 9. 待定

1. `enum`、`Option`、map、未知字段跳过、按名乱序匹配。
2. arena / borrowing / 混合输出：字段类型需要 allocator 投影（例如
   `String<&'a Arena>`），`TrDecodeCtx` 的闭集要按 allocator 参数化。
3. 嵌套用户类型：`sub_ctx` 已预留；父机如何约束子类型的字段集合还没有结论
   （可能需要在 `TrEncodable` / `TrDecodable` 上加一个字段集参数）。
4. MP 命名 map 模式：MP format 层目前只有 array 头，没有 fixmap/map16/map32；
   补上 map 头后，`FieldHead` 才能写/读 key 并校验。
5. MP 长度不匹配错误：目前复用 `MpDecodeKind::InvalidTag`；专门的
   `LengthMismatch` 种类留待公共错误枚举评审。
6. `try_into_output` 在子机已 `Success` 后仍返回 `Err` 的契约破坏：当前生成代码
   显式 `panic!`；若要去掉 panic，需要 ctx 提供 `contract_error` 之类的公共方法。
7. JSON 空白、完整转义、`\uXXXX`；MP 的 str/bin 长度上限错误。

## 10. 实施记录（每步一个可审的小提交）

1. `c08fe3c`：设计文档。
2. `ce5519b`：`abs_denco` 新增 `TrEncodable` / `TrEncodeCtx` / `TrEncodeValue` 与
   解码侧对应 trait；`abs_str` 变为必需依赖，`str_alloc` 保留为兼容 feature。
3. `81206a1`：JSON 编码上下文 + 字面量/字段头 token machine + 字段类型薄包装；
   4 个单元测试覆盖 1 字节窗口。
4. `1b44923`：JSON 解码上下文 + 字面量/字段头 token machine + 字段类型薄包装；
   8 个 JSON 单元测试通过。
5. `798164a`：手写 `Sample` 状态机集成测试；JSON 1 字节往返、错误重定位、
   同步/异步共用同一状态机（3 个测试）。
6. `b64bf02`：MP 位置模式上下文（array 头 + no-op 字段头/尾）+ 6 个单元测试。
7. `f8b5218`：`#[derive(Encode, Decode)]` 宏；JSON/MP 双格式 1 字节往返与错误
   偏移测试（4 个测试）。
8. `08ce2e3`：复用 JSON 测试的异步驱动，给宏生成物补 JSON/MP 异步往返测试
   （共 5 个测试）。

### 10.1 实施中的修正

- **薄包装而不是二次 impl**：给 `StrEncoder` / `BytesEncoder` 再实现
  `TrEncoder<String<Global>>` / `TrEncoder<Vec<u8, Global>>` 会让现有泛型测试
  在 `str` 与 `String` 之间出现 E0283；改为在格式 ctx 里定义薄包装类型。
- **MP 先做位置模式**：MP format 层没有 map 头；第一版用 array 头按字段顺序写值，
  命名 map 模式留到 MP format 层补 map 头之后。
- **生成代码的契约破坏**：子解码器 `Success` 后 `try_into_output` 仍失败时，
  生成代码 `panic!`；这是内部契约破坏，不是格式错误。是否需要改成 ctx 提供的
  错误构造，见 §9 第 6 条。

## 11. 验证结果（2026-12-04）

- `cargo test --workspace`：通过（含 `derive_sansio_` 的 5 个测试、
  `json_denco/tests/derive_probe_.rs` 的 3 个测试）。
- `cargo clippy --workspace --all-targets`：通过；仅保留 `abs_denco` 原有的
  `abs_mm` 未使用依赖告警。
- `cargo doc -p abs_denco -p json_denco -p mp_denco --no-deps`：通过。
- `python3 ../format_use_imports.py --check abs_denco/src json_denco/src mp_denco/src`：
  全部合规。
- 1 字节窗口：JSON/MP 的编码与解码都通过；异步驱动同时覆盖手写 `Sample`
  与宏生成物（JSON/MP 各一遍，异步字节与同步字节一致）。
