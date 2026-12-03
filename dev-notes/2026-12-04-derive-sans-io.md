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
| `begin_struct` | 写/读 `{` / `}` 对 | 写/读 array 或 map 头；位置/命名由 ctx 配置 |
| `field_head` | 写/读 `, "name":`，解码校验名字 | 位置：0 字节；命名：写/读 key |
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
4. `try_into_output` 在子机已 `Success` 后仍返回 `Err` 的契约破坏：目前倾向
   生成代码显式 `panic!` 或由 ctx 提供 `contract_error`；后者要再加一个公共方法。
5. JSON 空白、完整转义、`\uXXXX`；MP 的 str/bin 长度上限错误。

## 10. 实施顺序（每步一个可审的小提交）

1. 本文档。
2. `abs_denco`：新增上述 trait 与 `abs_str`/`alloc` 依赖；用假的 ctx 做单元测试。
3. JSON：`JsonEncodeCtx` / `JsonDecodeCtx` + 结构体 token machine + trivial
   `TrEncoder<T>` / `TrDecoder<T>` impl；在 `json_denco/tests/` 手写等价
   `Sample` 状态机，跑 1 字节同步往返与错误路径。
4. MP：同上，位置/命名两种结构体模式至少各测一条。
5. 异步：复用现有 `encode_async_` / `decode_async_` 驱动，跑同一组手写状态机。
6. `denco_macro`：实现 `#[derive(Encode, Decode)]`，与手写实现逐字节对比。
