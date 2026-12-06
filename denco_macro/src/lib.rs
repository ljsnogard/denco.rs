//! denco 的格式无关 derive 宏（v0.2 复合层）。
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
//! 生成物不 `pub`：它只通过 RPIT 出现在入口方法的返回位置，因此用户不需要、
//! 也无法命名生成物；跨 crate 时同样只暴露 trait。
//!
//! # 类型支持
//!
//! - 具名 struct / enum（unit / newtype / tuple / struct variant）；
//! - 标量：`u8`..`u128`、`i8`..`i128`、`f32`/`f64`、`bool`、`char`、`()`、
//!   `abs_str::String<A>`；
//! - `Option<leaf>` / `Option<用户类型>`（容器型 Option 用 `...OrNull` 析取）；
//! - 序列：`Vec<T>`（`T = u8`→Bytes）、`Vec<Option<T>>`、`Vec<用户类型>` /
//!   `Vec<Option<用户类型>>`、`VecDeque`/`LinkedList`/`BinaryHeap`/`BTreeSet`/
//!   `HashSet`（leaf 或用户类型元素）；
//! - 自由 map：`BTreeMap<K, V>` / `HashMap<K, V>`（K = String 或整数，
//!   V = leaf 或用户类型）；map value 位置的借用输出暂不支持（见下）；
//! - 数组/切片：`[T; N]`（leaf / 用户类型）、
//!   `Box<[T], A>`/`Rc<[T], A>`/`Arc<[T], A>`（leaf / 用户类型）；
//! - **arena 借用输出**（P3-3/P3-4/P3-5）：解码把值拷贝进调用方 arena
//!   （不是零拷贝输入借用），编码直接借出：
//!   - 支持的位置：struct 字段；**容器元素**（`Vec<&'a str>` /
//!     `Vec<Option<&'a str>>` / `Vec<&'a [u8]>` / `Vec<&'a mut [u8]>`）；
//!     **定长数组元素**（`[&'a str; N]` / `[&'a mut [u8]; N]`）；
//!     **`Box`/`Rc`/`Arc` 包装内部**（`Box<&'a str>` / `Arc<&'a [u8]>`）；
//!     **enum payload**（newtype/tuple payload 与 struct variant 字段的借用
//!     leaf 与借用切片 `&'a [T]`，以及 `&'a [Inner]` / `&'a mut [Inner]`）；
//!   - 借用形态：`&'a str`、`&'a [u8]` / `&'a mut [u8]`、`&'a [T]` /
//!     `&'a mut [T]`（`T` 为 leaf）、`&'a [Inner]` / `&'a mut [Inner]`，以及
//!     它们的 `Option<...>` 包装（`Option<&'a [Inner]>` 亦支持）；
//!   - 拷贝策略：`&'a str` / `&'a [u8]` 用 `copy_str_in` / `copy_bytes_in`
//!     即时拷贝；`&'a [T]` / `&'a [Inner]` 增量累积到 `Vec<_, A>` 后
//!     `into_boxed_slice() → Box::leak`（永久泄漏、arena 生命周期内有效，
//!     `&mut` 切片返回后仍可原地修改）；
//!   - **约束**（由生成物强制）：借用必须写**命名生命周期**；类型必须**恰好
//!     声明 1 个 allocator 类型参数**作为 arena（如 `Foo<'a, A: Allocator>`），
//!     解码时用 `denco_decoder_in(alloc, config)`（`A: Allocator + Clone`）；
//!     借用-only 的 struct 需 `#[denco(skip)] _alloc: PhantomData<A>` 占住
//!     allocator 参数（`PhantomData` 特判为无 wire 字段）；**enum 没有字段级
//!     witness**，纯借用 enum 的 `A` 必须出现在某个 payload 中（否则用户类型
//!     本身 E0392，derive 无法修复）；
//!   - 旧入口 `denco_decoder` 也生成（要求 `A: Default + 'a`），借用内存经
//!     `A::default()` 分配的 arena 泄漏；生产环境建议用 `_in`，旧入口主要保留
//!     兼容性（`A = Global` 时可用但会永久泄漏）；
//!   - `&'a mut [T]` 不支持 `#[denco(default)]`（`&mut [T]` 没有 `Default` 值）；
//! - **enum payload 容器**（P3-5c / batch 7）：借用 leaf / 借用切片 /
//!   `&'a [Inner]`（见上），序列容器（`Vec` / `VecDeque` / ... × leaf /
//!   用户类型元素）、自由 map、`Box`/`Rc`/`Arc` 包装，以及固定数组 `[T; N]` 与
//!   owned 切片 `Box<[T], A>`/`Rc<[T], A>`/`Arc<[T], A>`（leaf / 用户类型元素；
//!   `Box<[u8]>` 映射 Bytes 单值）；
//! - 包装：`Box<T>`/`Box<T, A>`/`Rc<T>`/`Arc<T>`（leaf / 用户类型）；
//! - 嵌套容器一层：`Vec<Vec<T>>`、`Vec<Option<Vec<T>>>`、
//!   `Option<Vec<Vec<T>>>`、`BTreeMap/HashMap<K, Vec<T>>`；
//! - 嵌套用户类型：struct 字段与 enum payload（newtype / tuple 元素 / struct
//!   variant 字段）可以是另一个同样派生了本宏的用户类型；父机以泛型静态子机
//!   组合（无 `dyn`、无堆分配），子机构造通过用户类型的 `denco_decoder` /
//!   `denco_encoder` 入口完成，因此生成物始终无需被命名；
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
//!     因此同一类型内的所有分配点（含子机与内层容器）天然共用同一 arena，无需
//!     额外机制；
//!   - **嵌套内层容器可显式 allocator**（P3-5d）：`Vec<Vec<T, A>, A>`（内层
//!     `A` 与 arena 同源）、`Vec<Vec<T, Global>, A>`（内层具体 allocator 用
//!     `Default` 构造）、`BTreeMap<K, Vec<T, A>>` 与 `Option<Vec<Vec<T, A>>>`
//!     均已支持；`Vec<map>`（map 作序列元素）的 map allocator 与集合容器
//!     （`BTreeSet`/`HashSet`）的 allocator 参数仍不支持；
//! - `#[denco(default)]` / `#[denco(skip)]`（struct 字段）。
//!
//! # 暂不支持
//!
//! - tuple struct、union、`where` 子句、非 allocator 的泛型参数；
//! - 借用输出的剩余边界：**map value 位置的借用**；**借用容器**
//!   （`Vec<&'a str>` 作为容器元素/payload，即「每元素一份借用容器」）；
//!   **`Option<容器>` payload**（三态语义未定）；借用 `BTreeSet` 等集合；
//!   `&mut [T]` 的 `#[denco(default)]`；
//! - 三层及以上嵌套容器（`Vec<Vec<Vec<T>>>`）；
//! - `Vec<map>`（map 作序列元素）的 map allocator 参数、集合容器
//!   （`BTreeSet`/`HashSet`）的 allocator 参数（内层容器显式 allocator 已支持，
//!   见 `dev-notes/2026-12-01-v0.2-sans-io-and-allocator.md` §8.7 A3 与
//!   `2026-12-05-p2-containers-and-allocator.md` §4.5）；
//! - `HashMap`/`HashSet` 的 no_std 等价物（`BTreeMap`/`BTreeSet` 是 no_std
//!   替代；注意 `HashMap` 迭代顺序随机、wire 不稳定）；
//! - `Output = &'a mut T` 原地构造（placement + 部分初始化 drop guard +
//!   unsafe 论证；与 sink/零拷贝输入借用一起作为 P4 候选，见
//!   `dev-notes/2026-12-01-v0.2-sans-io-and-allocator.md` §8.7 A4）；
//! - Rc/Arc 与 BTree* 的自定义 allocator（nightly `allocator_ext`/
//!   `btreemap_alloc`，P3 后续）；
//! - String 字段须写成路径最后一段为 `String` 的类型（`abs_str::String`）；
//!   类型别名（如 `use ... as Alias`）在宏看来不是 `String`。
//!
//! # 属性
//!
//! 类型级：
//!
//! - `#[denco(tag_width = "u16")]`（默认）或 `"u32"`：字段/variant tag 宽度；
//! - `#[denco(decoder = "...")]` / `#[denco(encoder = "...")]`：覆盖入口方法名。
//!
//! 字段/variant 级：
//!
//! - `#[denco(rename = "...")]`：规范名（wire 上的 key/name）；
//! - `#[denco(alias = "...")]`：解码时额外接受的名字（可重复）；
//! - `#[denco(tag = 1234)]`：显式 tag（冲突直接编译错误）；
//! - `#[denco(default)]`：字段可缺省，缺省时填 `Default::default()`；
//! - `#[denco(skip)]`：字段不出现在 wire 上，值取 `Default::default()`；
//!   `#[denco(skip)] _alloc: PhantomData<A>` 是借用输出类型的 allocator 参数
//!   witness（`PhantomData` 特判为无 wire 字段，不参与编解码）。
//!
//! # Examples
//!
//! ```ignore
//! use denco_macro::{Decode, Encode};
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
