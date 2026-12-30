//! denco 的格式无关 derive 宏（v0.3 复合层）。
//!
//! 本 crate 是 v0.3 的独立 derive crate（包名 `denco_derive`、导入名
//! `denco_derive`）；旧 `denco_macro` 冻结在 v0.2 语义，不再与本 crate 共用。
//!
//! 本 crate 生成 **私有** 的复合层状态机，并在用户类型上生成 inherent 用户
//! 入口（方案 A，见 `dev-notes/2026-12-05-derive-user-entry.md`）：
//!
//! - [`macro@Decode`]：生成 `__DencoDecode{Type}`（实现
//!   `abs_denco::message::TrMessageDecoder`）与
//!   `pub fn denco_decoder(&MessageConfig) -> impl TrMessageDecoder<Output = Self>`；
//!   若类型**恰有 1 个 allocator 类型参数**，额外生成
//!   `pub fn denco_decoder_in(alloc, &MessageConfig)`（P3-2：arena-owned 容器，
//!   `A: Allocator + Clone`、不要求 `Default`；0 个或 ≥2 个参数的类型不生成）；
//! - [`macro@Encode`]：生成 `__DencoEncode{Type}`（实现
//!   `abs_denco::message::TrMessageEncoder`）与
//!   `pub fn denco_encoder(&MessageConfig) -> impl TrMessageEncoder<'_>`。
//!
//! 同时，`Decode` / `Encode` 会在用户类型上实现用户类型入口 trait
//! `abs_denco::message::TrDecode` / `TrEncode`（目标类型参数化，默认可为
//! `T = Self`）：
//!
//! - `TrDecode::decoder_with_ctx(ctx)`：0 个 allocator 参数用
//!   `type Alloc = Global`（或泛型委托的 `type Alloc = <B as TrDecode>::Alloc`）+
//!   `denco_decoder`；1 个 allocator 参数用 `type Alloc = A` + 隐藏 provider
//!   入口，由 `TrDecodeCtx::Provider` 决定 allocator 来源（`DefaultProvider` /
//!   `ValueProvider`）；≥2 个参数暂不生成；
//! - `TrEncode::encoder_with_ctx(value, ctx)`：所有 allocator 数量都生成，内部
//!   调用 `denco_encoder`（或改名后的入口）；需要 `value.encoder_with_ctx(config)`
//!   方法语法时引入 `abs_denco::message::TrEncodeExt`。
//!
//! 这两个 trait 只统一“构造 parser / generator”，不改变生成的状态机、wire
//! 字节或子机 wiring。需要 `T: TrEncode + TrDecode` 泛型约束时用它们。
//!
//! 生成物不 `pub`：它只通过 RPIT 出现在入口方法的返回位置，因此用户不需要、
//! 也无法命名生成物；跨 crate 时同样只暴露 trait。
//!
//! 开启 `denco_derive/type-id`（并同时开启 `abs_denco/type-id`）后，额外提供
//! 显式的 `TrHasTypeId` derive（`type-id` feature），生成结构化类型指纹；它不随
//! [`macro@Encode`] / [`macro@Decode`] 附带，递归/手写/固定 ID 类型应手写
//! `impl abs_denco::type_id::TrHasTypeId`。适配器属性（`as` / `encode_as` /
//! `decode_as`）不影响 type-id 输入（字段名与字段类型决定指纹）。
//!
//! # 类型支持
//!
//! - 具名 struct、tuple struct（`struct Pair(T0, T1)`）与 enum（unit / newtype /
//!   tuple / struct variant）；unit struct 与 union 暂不支持；
//! - **`where` 子句与泛型参数**（issue #17 方案 A）：生命周期、类型、const
//!   泛型参数与 `where` 子句都会保存并转发到生成物（parser / generator /
//!   入口 / `TrDecode` / `TrEncode` / `TrHasTypeId` impl）；allocator 约束可以
//!   写在参数声明上，也可以写在 `where` 子句里
//!   （`struct Foo<A> where A: Allocator`）。`where Self: ...` 自指谓词在内部
//!   生成物上会被重写为用户类型（`Foo<...>`）；
//! - **泛型委托字段**（issue #17 方案 B）：**必填直接位置**（具名 struct 字段、
//!   tuple struct 字段、enum newtype payload、tuple 元素、struct variant 字段）
//!   的声明类型是普通
//!   类型参数 `B` 时，父机不展开 `B` 的 wire，而是在入口用
//!   `B::decoder_with_ctx(ctx)` / `B::encoder_with_ctx(config)` 构造子机，随后
//!   转发子机的 `start()` / 事件 / 生成器动作，并在 `Done` 后收尾：
//!   - 0 allocator 父类型：`type Alloc = <B as TrDecode>::Alloc`，`TrDecode`
//!     入口把 ctx 的 allocator 共享给子机；旧入口 `denco_decoder` 额外要求
//!     `B: TrDecode<Alloc = Global>`（0 allocator 无法凭空构造任意 `B::Alloc`
//!     的 provider）；
//!   - 1 allocator 父类型：要求 `B: TrDecode<Alloc = A>`，父 provider 原样传给
//!     子机（旧入口 / `denco_decoder_in` 均可）；
//!   - ≥2 allocator 父类型：decode 侧在宏展开期报错（无法确定子机 allocator）；
//!   - `#[denco(skip)]` / `PhantomData<T>` 字段不构造子机；
//!     `#[denco(default)]` 的委托字段缺省时不读取子机；
//!   - `Option<B>`、`Vec<B>`、`Box<B>`、map value、`Inner<B>` 泛型实参等仍
//!     不支持（需要 null / 元素形态或具体 wire 结构，属后续阶段）；
//! - 标量：`u8`..`u128`、`i8`..`i128`、`f32`/`f64`、`bool`、`char`、`()`、
//!   `abs_str::String<A>`；
//! - `Option<leaf>` / `Option<用户类型>`（容器型 Option 用 `...OrNull` 析取）；
//! - 序列 / 集合：`Vec<T>`（`T = u8`→Bytes）、`Vec<Option<T>>`、`Vec<用户类型>` /
//!   `Vec<Option<用户类型>>`、`VecDeque`/`LinkedList`/`BinaryHeap`/`BTreeSet`/
//!   `HashSet`（元素为 leaf / 用户类型 / 下列任意受支持的嵌套容器）；
//!   allocator / hasher 形式支持 `Vec<T,A>`、`BTreeSet<T,A>`、
//!   `HashSet<T,S>`、`HashSet<T,S,A>`；
//! - 定长数组 `[T; N]`：元素可以是 leaf、借用 leaf（`&'a str` / `&'a [u8]`）、
//!   借用切片（`&'a [U]`）、用户类型或**任意受支持的嵌套容器**——
//!   `[[U; M]; N]`、`[Vec<T>; N]`、`[BTreeMap<K, V>; N]`、`[&'a [U]; N]` 等；
//! - 自由 map：`BTreeMap<K, V>` / `BTreeMap<K, V, A>` /
//!   `HashMap<K, V>` / `HashMap<K, V, S>` / `HashMap<K, V, S, A>`
//!   （K = String / 整数标量，或实现 `abs_denco::message::TrMapKey` 的叶子形状
//!   用户类型（无 tag、且全部 variant 是 String / 整数叶子的 enum）；V = leaf、
//!   用户类型或**任意受支持的嵌套容器**，如
//!   `BTreeMap<K, Vec<Vec<T>>>` / `BTreeMap<K, [T; N]>`）；
//! - 包装：`Box<T>`/`Box<T, A>`/`Rc<T>`/`Arc<T>`（内部为 leaf / 用户类型 /
//!   借用 leaf / **借用切片** `Box<&'a [T]>` / `Box<&'a [Inner]>`）；
//! - **任意深度嵌套容器**（S4 起）：序列 / 集合 / 自由 map / 定长数组 / owned
//!   切片 / 包装可在任意受支持位置递归组合——`Vec<Vec<Vec<T>>>`、四层以上、
//!   `Vec<Vec<[T; N]>>`、`Vec<Vec<BTreeMap<K, Vec<T>>>>`、
//!   `BTreeMap<K, Vec<Vec<T>>>` 等都由递归 schema（`Wire` 树是唯一表示）与
//!   可组合容器子机表达；wire 与手写同样结构的嵌套容器一致，无「一层」限制；
//! - **arena 借用输出**（P3-3/P3-4/P3-5/P3-5b/S4）：解码把值拷贝进调用方 arena
//!   （不是零拷贝输入借用），编码直接借出：
//!   - 支持的位置：struct 字段；**容器元素**（`Vec<&'a str>` /
//!     `Vec<Option<&'a str>>` / `Vec<&'a [u8]>` / `Vec<&'a mut [u8]>`）；
//!     **容器的借用切片元素**（`Vec<&'a [T]>` / `Vec<&'a [Inner]>`，语义见下）；
//!     **定长数组元素**（`[&'a str; N]` / `[&'a mut [u8]; N]` / `[&'a [T]; N]`）；
//!     **`Box`/`Rc`/`Arc` 包装内部**（借用 leaf 与 `Box<&'a [T]>` /
//!     `Box<&'a [Inner]>`）；**enum payload**（newtype/tuple payload 与 struct
//!     variant 字段的借用 leaf、借用切片 `&'a [T]` / `&'a [Inner]`，以及
//!     `Option<&'a [Inner]>`；payload 的借用容器仍拒绝，见下）；
//!   - 借用形态：`&'a str`、`&'a [u8]` / `&'a mut [u8]`、`&'a [T]` /
//!     `&'a mut [T]`（`T` 为 leaf 或已派生用户类型），以及它们的
//!     `Option<...>` 包装（字段 / 数组元素 / 包装位置）；
//!   - **每元素一份借用切片**（S4 定稿语义）：`Vec<&'a [T]>` /
//!     `Vec<&'a [Inner]>` 的**每个元素独立累积后 `Box::leak`**——N 个元素即 N 份
//!     独立 arena 分配，各自永久泄漏到 arena 生命周期结束（不共享一段切片）；
//!     类型需恰好声明 1 个 allocator 类型参数作为 arena，并满足 `A: 'a` 与
//!     元素类型 `'a` 约束；
//!   - 拷贝策略：`&'a str` / `&'a [u8]` 用 `copy_str_in` / `copy_bytes_in`
//!     即时拷贝；`&'a [T]` / `&'a [Inner]`（含每元素借用切片）增量累积到
//!     `Vec<_, A>` 后 `into_boxed_slice() → Box::leak`（`&mut` 切片返回后仍可
//!     原地修改）；
//!   - **约束**（由生成物强制）：借用必须写**命名生命周期**；类型必须**恰好
//!     声明 1 个 allocator 类型参数**作为 arena（如 `Foo<'a, A: Allocator>`），
//!     解码时用 `denco_decoder_in(alloc, config)`（`A: Allocator + Clone`）；
//!     借用-only 的 struct 用 `_alloc: PhantomData<A>` 占住 allocator 参数
//!     （`PhantomData` 字段自动不参与 wire / 扫描，不需要 `#[denco(skip)]`）；
//!     **enum 没有字段级 witness**，纯借用 enum 的 `A` 必须出现在某个 payload
//!     中（否则用户类型本身 E0392，derive 无法修复）；
//!   - 旧入口 `denco_decoder` 也生成（要求 `A: Default + 'a`），借用内存经
//!     `A::default()` 分配的 arena 泄漏；生产环境建议用 `_in`，旧入口主要保留
//!     兼容性（`A = Global` 时可用但会永久泄漏）；
//!   - `&'a mut [T]` 不支持 `#[denco(default)]`（`&mut [T]` 没有 `Default` 值）；
//! - **enum payload 容器**（P3-5c / batch 7）：借用 leaf / 借用切片 /
//!   `&'a [Inner]`（见上），序列容器（`Vec` / `VecDeque` / ... × leaf /
//!   用户类型元素）、自由 map、`Box`/`Rc`/`Arc` 包装，以及固定数组 `[T; N]` 与
//!   owned 切片 `Box<[T], A]`/`Rc<[T], A>`/`Arc<[T], A>`（leaf / 用户类型元素；
//!   `Box<[u8]>` 映射 Bytes 单值）；
//! - 嵌套用户类型：struct 字段与 enum payload（newtype / tuple 元素 / struct
//!   variant 字段）可以是另一个同样派生了本宏的用户类型；父机以泛型静态子机
//!   组合（无 `dyn`、无堆分配），子机构造通过用户类型的 `denco_decoder` /
//!   `denco_encoder` 入口完成，因此生成物始终无需被命名。**用户类型元素**目前
//!   支持的位置：struct 字段、`Vec` / 序列容器元素、`Vec<Vec<User>>`、数组
//!   元素、owned 切片元素、借用切片元素、map value、`Vec<map>` value、
//!   `Box<User>`；更深组合（如 `Vec<Vec<Vec<User>>>`）见「暂不支持」；
//! - allocator 投影：`Vec<T, A>`、`String<A>`、`Box<T, A>`/owned 切片 allocator
//!   与 allocator 泛型用户类型 `Foo<A: Allocator>`：
//!   - 旧入口 `denco_decoder` 要求 `A: Default`（既有 P2 兼容路径）；
//!   - 新入口 `denco_decoder_in(alloc, config)` 要求 `A: Clone`、**不**要求
//!     `Default`，典型用法是把 arena handle（如 `&'a Arena`）作为 `A`；
//!   - 类型声明上的约束会原样转发：若声明写成 `A: Allocator + Default`，新入口
//!     同样受 `Default` 限制；
//!   - 具体 allocator 字段（如 `Vec<u8, MyArena>`，不来自类型参数）仍走
//!     `Default`，`denco_decoder_in` 不接管；
//!   - provider 每次 `alloc()` 在 `A = &'a Arena` 时返回同一 arena 的句柄副本，
//!     因此同一类型内的所有分配点（含子机、内层容器、每元素借用切片）天然共用
//!     同一 arena，无需额外机制；
//!   - **嵌套内层容器可显式 allocator**（P3-5d）：`Vec<Vec<T, A>, A>`（内层
//!     `A` 与 arena 同源）、`Vec<Vec<T, Global>, A>`（内层具体 allocator 用
//!     `Default` 构造）、`BTreeMap<K, Vec<T, A>>` 与 `Option<Vec<Vec<T, A>>>`
//!     均已支持；
//!   - **map / set 的 allocator 与 hasher 参数**（#20）：
//!     - `BTreeMap<K, V, A>` / `BTreeSet<T, A>` 解码用 `new_in(alloc)`；allocator
//!       类型参数走 provider，具体 allocator 走 `Default`；`A: AllocatorClone`
//!       会被识别（声明 / `where` 子句均可），需要 nightly `allocator_ext` /
//!       `btreemap_alloc`；
//!     - `HashMap<K, V, S, A>` / `HashSet<T, S, A>` 解码用
//!       `with_hasher_in(S::default(), alloc)`；`S` 需 `Default + BuildHasher`，
//!       `A` 走 provider / `Default`；不带 allocator 的 `HashSet<T, S>` /
//!       `HashMap<K, V, S>` 同样支持自定义 hasher；
//!     - `HashMap` / `HashSet` 的生成物引用 `::std::collections`，因此只要求
//!       **用户 crate** 启用 std；`abs_denco` 仍是 no_std，不需要 `std` feature；
//! - `#[denco(default)]` / `#[denco(skip)]`（struct 字段；tuple struct 只支持
//!   `skip` 与 `PhantomData`，见下）；
//! - `PhantomData<T>` 字段自动跳过（不需要注解，见下）。
//!
//! # tuple struct（字段序列）
//!
//! `struct Pair(T0, T1, ...)` 的 wire 是**字段序列**（JSON 数组 / MessagePack
//! 数组），位置固定：
//!
//! - 每个非跳过字段占一个位置，按声明顺序写出；`#[denco(skip)]` 与
//!   `PhantomData<T>` 字段不上 wire，解码时填 `Default::default()`；
//! - 字段可写 `as` / `encode_as` / `decode_as` 与 `skip`，能力与具名 struct
//!   字段一致（含容器、借用输出、泛型委托、自定义 allocator）；字段上**不支持**
//!   `rename` / `alias` / `tag` / `#[denco(default)]`（没有 key 与缺省位置，
//!   宏期报错；可选性请用 `Option<T>`）；
//! - `Option<T>` 字段**始终占位**：`None` 写显式 null（不受
//!   `OptionRepr::Absent` 影响，否则后续位置错位）；解码时该位置的显式 null
//!   落为 `None`（非 `Option` 字段收到 null 仍报类型错误）；
//! - **单字段 tuple struct**（`struct Wrapper(T)`）按 1 元组编码为单元素序列
//!   `[T]`；不采用 serde 的 newtype 透明约定。需要透明编码请使用类型级适配器
//!   或手写 codec；
//! - **unit struct**（`struct Empty;`）与 `union` 暂不支持；无字段 tuple struct
//!   （`struct Empty();`）编码为空序列 `[]`；
//! - 解码由私有具名影子 parser + 序列翻译包裹器实现，编码由具名 struct
//!   generator + 动作翻译包裹器实现，因此具名 struct 的能力（0/1/≥2 allocator
//!   的入口生成、`TrDecode`/`TrEncode`、泛型委托、借用输出、嵌套用户类型）对
//!   tuple struct 同样成立；`TrHasTypeId` 对 tuple struct 使用独立的
//!   `STRUCT_TUPLE` 标签（按位置写入字段类型，不写字段名）。
//!
//! # untagged 叶子 enum（默认 auto）
//!
//! derive 在 schema 扫描阶段判定 enum 能否 untagged：所有 variant 必须是 unit 或
//! 单个叶子 payload（标量 / `String<A>` / `Vec<u8>`），且 kind 集合能被 token
//! 层唯一收敛（重复 kind、非整数族重叠不行）。eligible 的 enum **默认生成
//! untagged 表示**：wire 就是 payload 本身，没有 enum 包裹 / variant tag。
//!
//! ```ignore
//! #[derive(Clone, Debug, PartialEq, Eq, Decode, Encode)]
//! enum HeaderKey<A: ::core::alloc::Allocator> {
//!     Num(u16),
//!     Text(abs_str::String<A>),
//! }
//! ```
//!
//! - `#[denco(tagged)]`：显式要求 tagged（MP `[variant_tag, payload]` / JSON
//!   `["Variant", payload]`）。variant 的显式 `tag` / `rename` / `alias` 与显式
//!   `tag_width` 也表达 tagged 意图；auto 下遇到它们退回 tagged。
//! - `#[denco(untagged)]`：要求 untagged；扫描不可行时编译错误（不静默退回）。
//! - 整数重叠（`u16` + `u32`）允许：由 token 层按值收敛（300 → 窄的 variant，
//!   70000 → 宽的 variant）；非整数族必须 wire-disjoint（`String|Char`、
//!   `Bytes|U128|I128`、`F32|F64`）。
//! - `Option` payload、tuple / struct variant、借用 payload（`&'a str` /
//!   `&'a [u8]`）不属于 eligible：auto 下退回 tagged，显式 `untagged` 时报错。
//! - 这是 **compile-time 表示**：untagged 类型的 `MpFormatConfig::enum_repr`
//!   与 JSON 的 enum 包裹配置不生效。
//! - 默认 auto 意味着「同一类型在旧版本 tagged、新版本 untagged」是潜在 wire
//!   breaking；需要稳定 tagged 的类型请写 `#[denco(tagged)]`。
//!
//! # v0.3 适配器与缺省值
//!
//! ## 属性
//!
//! `#[denco(as = ...)]`（双向）、`#[denco(encode_as = ...)]`（仅编码）、
//! `#[denco(decode_as = ...)]`（仅解码）可用于：
//!
//! - 具名 struct 字段；
//! - enum newtype / tuple variant 的 payload 元素（`V(#[denco(as = A)] T)`，
//!   newtype variant 上也可写 `#[denco(as = A)] V(T)`）；
//! - enum struct variant 的字段；
//! - 整个类型（`#[denco(as = A)] struct Foo { ... }`）。
//!
//! `as` 同时作用于两个方向，不能与 `encode_as` / `decode_as` 同时写。
//! `encode_as` / `decode_as` 只影响对应方向：未指定方向先按正常 schema 展开；
//! 若字段类型是普通用户类型（含手写 codec 类型、无 inherent 入口）或无法按
//! schema 展开，未指定方向改用具名 `Same` 适配器委托目标类型自身的
//! `TrEncode` / `TrDecode`；内置叶子 / 容器 / `Option<...>` 等仍走 schema。
//! 适配器类型表达式中的 `_` 解析为
//! `::abs_denco::message::adapters::Same`（递归，例如
//! `BTreeMap<_, Vec<DisplayFromStr>>`、`Vec<_>`）。
//!
//! ## 字段 / payload 委托语义
//!
//! 带适配器的字段 / payload 是**不透明子机**：父机不展开其 wire schema。
//!
//! - decode：`<Adapter as TrDecode<FieldTy>>::decoder_with_ctx(
//!   <Adapter as AdapterDecode<ParentAlloc, FieldTy>>::decode_ctx(&parent_ctx))`；
//! - encode：`<Adapter as TrEncode<FieldTy>>::encoder_with_ctx(value, config)`；
//! - 父机转发子机的 `start()` / 动作（含 `NeedAny*`）/ 事件（含
//!   `SourceSpan`）/ `ack`，子机 `Done` 后 `finish()` 取值；编码侧
//!   `EncodeAction::Fail` 原样透传。
//!
//! `FieldTy` 语法上是 `Option<...>` 时父机仍拥有 presence / count 逻辑：编码在
//! `OptionRepr::Absent` 且值为 `None` 时省略字段（不调用适配器），`OptionRepr::Null`
//! 时把整个 `&Option<T>` 交给适配器写显式 null；显式 null 解码事件原样转发给
//! 子机，不触发 `initial_value`。
//!
//! ## 缺失字段与 `initial_value`
//!
//! 只有**适配器字段**与**泛型委托字段 `B`** 使用 codec 的 `initial_value`：
//!
//! 1. `#[denco(default)]`：取 `FieldTy::default()`（最高优先级，不调用
//!    `initial_value`）；
//! 2. 否则 `<codec>::initial_value(&child_ctx)`；适配器使用
//!    `AdapterDecode::decode_ctx` 投影出的子上下文，委托字段直接用父上下文；
//! 3. 否则报 `MissingField`。
//!
//! `initial_value` 惰性求值：仅在 `StructEnd` 且字段缺失时调用；显式 null 与
//! 缺失分开（null 由子机处理，不触发 initial）。普通字段（无适配器、非泛型委托）
//! 维持 v0.2 语义：`Required` 缺失报 `MissingField`、`Option` 缺失为 `None`、
//! `#[denco(default)]` 取 `Default::default()`，**不**调用 codec 的
//! `initial_value`。MP 固定顺序（Array）布局下 token 层为每个位置发
//! `FieldKey::Index`，字段始终在场，不会走缺失分支。
//!
//! ## 父上下文
//!
//! 含解码适配器或泛型委托的 parser 会持有可克隆的父上下文：0 个 allocator 且
//! 无委托时是 `DecodeCtx<Global, DefaultProvider>`；1 个 allocator 时是
//! `DecodeCtx<A, Provider>`（由 `TrDecodeCtx::Provider` 决定）；
//! 0 个 allocator 且有委托时是泛型 `__C: TrDecodeCtx<Alloc = <B as TrDecode>::Alloc>`。
//! 因此 0-alloc 父类型（含泛型委托）与 1-alloc 父类型的适配器字段都能经
//! `denco_decoder` / `denco_decoder_in` / 隐藏入口与 `TrDecode` 使用。
//!
//! ## 类型级适配器
//!
//! 类型级 `as` / `encode_as` / `decode_as` 让生成的 `TrEncode` / `TrDecode`
//! 直接转发给适配器（`TrDecode` 同时转发 `initial_value`；`Alloc` 取适配器的
//! `Alloc`），并生成转发到适配器的 inherent 入口（`denco_encoder` /
//! `denco_decoder`；1 个 allocator 参数时另生成 `denco_decoder_in` 与隐藏
//! provider 入口）。该路径**不生成字段 schema 的 parser / generator**
//! （因此也不生成 untagged 的 `TrMapKey`）；`TrHasTypeId` 的字段指纹仍按字段
//! schema 计算，不受 `as` 影响。`_` / `Same` 在类型级表示「走自身 codec」，
//! 不生成转发 impl，按普通 schema 生成。
//!
//! inherent 解码入口的上下文按适配器所需 allocator 构造：0 allocator 用
//! `DecodeCtx<Global, DefaultProvider>`（要求适配器 `Alloc = Global`）；1 个
//! allocator 参数时 `denco_decoder` 要求 `A: Default`、`denco_decoder_in` 要求
//! `A: Clone`，且都要求适配器 `Alloc = A`（如 `FromInto<u16>` 适配字段 schema
//! 类型、`Hex`/`Vec<Hex>` 适配 `Vec<u8, A>`）；≥2 个 allocator 参数只生成
//! `Global` 上下文的 `denco_decoder`（要求适配器 `Alloc = Global`），不生成
//! `denco_decoder_in`。嵌套用户类型字段的子机仍走子类型的 inherent 入口，因此
//! 类型级适配器类型作为嵌套字段时经 `denco_encoder` / `denco_decoder` 转发，
//! 或显式写 `#[denco(as = Same)]` 经适配器协议转发。
//!
//! # 暂不支持
//!
//! - unit struct、union（无字段 tuple struct `struct Empty();` 是空序列，可用）；
//! - **委托字段的非直接位置**：`Option<B>`、`Vec<B>`、`Box<B>`、map value，
//!   以及 `Inner<B>` 这类把普通泛型参数作为用户类型实参的形态（需要 null /
//!   元素形态或具体 wire 结构，属后续阶段）；const 泛型也不能作为数组长度
//!   （只接受整数字面量）；
//! - **map value 位置的借用输出**（任意深度：`BTreeMap<K, &'a str>`、value 内
//!   含借用切片的容器等）；借用 `BTreeSet` 等集合；`&mut [T]` 的
//!   `#[denco(default)]`；
//! - **enum payload 的借用容器**（`Vec<&'a str>` / `Vec<&'a [T]>` 等「每元素
//!   借用」payload）、**payload 位置的 `Option<容器>`**（三态语义未定）、
//!   payload 的嵌套序列 / map 序列（`Vec<Vec<T>>` / `BTreeMap<K, Vec<T>>` /
//!   `Vec<BTreeMap<..>>`）；
//! - **包装容器内部的嵌套容器**（`Box<Vec<T>>` 等；包装内部只放开 leaf / 用户
//!   类型 / 借用 leaf / 借用切片）；
//! - **三层以上容器里的用户类型元素尚未接线**（`Vec<Vec<Vec<User>>>`、
//!   `Vec<[User; N]>`、`Vec<Box<User>>` 等；递归子机本身已具备，属后续阶段，
//!   derive 会给出明确编译错误）；
//! - `Option<Option<T>>`（三态表示未定）；`Option<...>` 作为借用切片元素 /
//!   数组元素 / 集合元素 / map value（容器型 Option 只支持字段 / 元素位置）；
//! - `Box<[u8]>` / `Rc<[u8], A>` / `Arc<[u8], A>`（wire 上的 Bytes 单值）作为
//!   容器元素 / 数组元素 / map value（Bytes 单值不参与嵌套容器）；
//! - 集合 / map 的 allocator 与 hasher 参数均已支持（见上）；`HashMap` /
//!   `HashSet` 仍需要用户 crate 有 std；
//! - **JSON 下的自定义 map key**：JSON 对象 key 恒为字符串，`u16 | str` 这类无
//!   tag 联合无法区分 `"42"` 是整数还是字符串，因此 JSON 的解码与编码都报
//!   `UnsupportedMapKey`；MessagePack 支持并保往返。自定义 key 类型必须是
//!   `#[derive(Decode)]` 的无 tag enum（自动生成 `TrMapKey`），手写 codec 的
//!   类型可手动实现 `TrDecode` + `TrMapKey`；
//! - `HashMap`/`HashSet` 的 no_std 等价物（`BTreeMap`/`BTreeSet` 是 no_std
//!   替代；注意 `HashMap` 迭代顺序随机、wire 不稳定）；
//! - `Output = &'a mut T` 原地构造（placement + 部分初始化 drop guard +
//!   unsafe 论证；与 sink/零拷贝输入借用一起作为 P4 候选，见
//!   `dev-notes/2026-12-01-v0.2-sans-io-and-allocator.md` §8.7 A4）；
//! - Rc/Arc 与 BTree* 的自定义 allocator（nightly `allocator_ext`/
//!   `btreemap_alloc`，P3 后续）；
//! - String 字段须写成路径最后一段为 `String` 的类型（`abs_str::String`）；
//!   类型别名（如 `use ... as Alias`）在宏看来不是 `String`；
//! - **适配器作为 map key 的非 `Same` 形式**：map key 需要 `TrMapKey`（wire
//!   候选 kind 与编码投影），适配器 key 目前只支持 `_` / `Same`（走 key 类型自身
//!   的 `TrMapKey`）；`BTreeMap<Check<...>, V>` 等非 `Same` key 适配器不支持；
//! - **≥2 个 allocator 的类型使用解码适配器字段 / 泛型委托字段**：`TrDecode` 与
//!   parser 无法确定子上下文 allocator 来源，宏期报错（≥2 allocator 本身也不生成
//!   `TrDecode`）；
//! - **动态 untagged**：`#[denco(untagged)]` 含非叶子（或带适配器）payload 的枚举
//!   暂不支持；untagged 只接受静态可判定叶子 kind 的 variant；
//! - 类型级适配器不生成字段 schema parser / generator，因此不生成 untagged 的
//!   `TrMapKey`；类型若需要作为 map key，请不要用类型级适配器（或手写 `TrMapKey`）；
//! - 类型级适配器的 inherent 入口受上述 allocator / `Alloc` 匹配限制；无法匹配时
//!   请改用 `TrEncode` / `TrDecode` trait 入口（适配器 `Alloc` 可不同）；
//! - `PhantomData` 字段与 `#[denco(skip)]` 字段不能带适配器属性。
//!
//! # 属性
//!
//! 类型级：
//!
//! - `#[denco(tag_width = "u16")]`（默认）或 `"u32"`：字段/variant tag 宽度；
//! - `#[denco(decoder = "...")]` / `#[denco(encoder = "...")]`：覆盖入口方法名；
//! - `#[denco(as = ...)]` / `#[denco(encode_as = ...)]` / `#[denco(decode_as = ...)]`：
//!   类型级适配器（生成转发到适配器的 `TrEncode` / `TrDecode` impl）。
//!
//! 字段/variant 级：
//!
//! - `#[denco(rename = "...")]`：规范名（wire 上的 key/name）；
//! - `#[denco(alias = "...")]`：解码时额外接受的名字（可重复）；
//! - `#[denco(tag = 1234)]`：显式 tag（冲突直接编译错误）；
//! - `#[denco(default)]`：字段可缺省，缺省时填 `Default::default()`；
//! - `#[denco(skip)]`：字段不出现在 wire 上，值取 `Default::default()`；
//!   （tuple struct 字段按位置编码，只支持 `skip`，不支持 `rename` / `alias` /
//!   `tag` / `default`。）
//! - `#[denco(as = ...)]` / `#[denco(encode_as = ...)]` / `#[denco(decode_as = ...)]`：
//!   字段 / payload 级适配器（不透明子机委托；语义见上）；
//! - `PhantomData<T>` 字段：自动「不参与 wire、不参与扫描」，不需要任何注解；
//!   常用于给借用输出类型占住 allocator 参数（`_alloc: PhantomData<A>`）或纯
//!   标记。若将来需要「从 `PhantomData<A>` 提取 allocator 类型」的特殊语义，
//!   应另起属性名，不复用 `skip`。
//!
//! # 用户类型 codec trait
//!
//! `#[derive(Encode, Decode)]` 同时生成 `TrEncode` / `TrDecode` 实现：
//!
//! ```ignore
//! use abs_denco::message::{DecodeCtx, TrDecode, TrEncode};
//!
//! // 0 allocator：T::Alloc = Global
//! let ctx = DecodeCtx::value(format_config.message, core::alloc::Global);
//! let parser = Sample::decoder_with_ctx(ctx);
//!
//! // 1 allocator：A = &'a Arena，ctx 用 ValueProvider
//! let ctx = DecodeCtx::value(format_config.message, &arena);
//! let parser = ArenaOwned::<&Bump>::decoder_with_ctx(ctx);
//!
//! // 编码：ctx 只需要 MessageConfig
//! let generator = sample.encoder_with_ctx(format_config.message);
//! ```
//!
//! # Examples
//!
//! ```ignore
//! use denco_derive::{Decode, Encode};
//!
//! #[derive(Debug, PartialEq, Encode, Decode)]
//! struct Sample {
//!     id: u64,
//!     name: abs_str::String<core::alloc::Global>,
//! }
//! ```
//!
//! ```ignore
//! let message_config = mp_denco::message::MpFormatConfig::map_tag_default().message;
//! let parser = Sample::denco_decoder(&message_config);
//! let mut decoder = mp_denco::message::MpDecoder::new(parser, config);
//! ```

use proc_macro::TokenStream;

use zyn::{proc_macro2::TokenStream as TokenStream2, syn::DeriveInput};

mod dec_machine_;
mod decode_;
mod enc_machine_;
mod encode_;
mod schema_;
mod tuple_;
#[cfg(feature = "type-id")]
mod type_id_;
mod wire_;

/// 解析 derive 输入为格式无关 schema。
fn parse_schema_input_(input: TokenStream) -> Result<schema_::TypeSchema, zyn::syn::Error> {
    let input: DeriveInput = zyn::syn::parse2(TokenStream2::from(input))?;
    schema_::parse_schema_(&input)
}

/// 生成格式无关的解码 parser 与 `denco_decoder` 入口。
///
/// 支持的类型与 `#[denco(...)]` 属性见 crate 文档。
#[proc_macro_derive(Decode, attributes(denco))]
pub fn derive_decode_(input: TokenStream) -> TokenStream {
    match parse_schema_input_(input).and_then(|schema| decode_::expand_decode_(&schema)) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

/// 生成格式无关的编码 generator 与 `denco_encoder` 入口。
///
/// 支持的类型与 `#[denco(...)]` 属性见 crate 文档。
#[proc_macro_derive(Encode, attributes(denco))]
pub fn derive_encode_(input: TokenStream) -> TokenStream {
    match parse_schema_input_(input).and_then(|schema| encode_::expand_encode_(&schema)) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

/// 为 struct（具名 / tuple）或 enum 派生 `abs_denco::type_id::TrHasTypeId`。
///
/// 本 derive 只在 `denco_macro/type-id` 开启时存在，并且必须与
/// `abs_denco/type-id` 同时开启。它生成 `TYPE_ID_128` / `TYPE_ID_64` /
/// `TYPE_ID_32` 与 `TYPE_NAME`；三个宽度分别用原生 32/64/128 位哈希计算。
///
/// 显式派生由调用方选择：递归类型、手写 codec 类型或需要固定线上 ID 的类型
/// 不要派生本宏，直接手写 `impl abs_denco::type_id::TrHasTypeId`。
///
/// `#[denco(tag)]` / `#[denco(tag_width)]` 不参与指纹；`#[denco(skip)]` 与
/// `PhantomData<T>` 字段不参与；`#[denco(default)]` / `#[denco(alias)]` 不影响；
/// `#[denco(rename)]` 参与。规范输入与稳定性契约见 `abs_denco::type_id` 模块文档。
#[cfg(feature = "type-id")]
#[proc_macro_derive(TrHasTypeId, attributes(denco))]
pub fn derive_tr_has_type_id_(input: TokenStream) -> TokenStream {
    match parse_schema_input_(input).map(|schema| type_id_::expand_(&schema)) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}
