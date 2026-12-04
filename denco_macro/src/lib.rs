//! denco 的格式无关 derive 宏（v0.2 复合层）。
//!
//! 本 crate 生成 **私有** 的复合层状态机，并在用户类型上生成 inherent 用户
//! 入口（方案 A，见 `dev-notes/2026-12-05-derive-user-entry.md`）：
//!
//! - [`macro@Decode`]：生成 `__DencoDecode{Type}`（实现
//!   `abs_denco::message::TrMessageDecoder`）与
//!   `pub fn denco_decoder(&MessageConfig) -> impl TrMessageDecoder<Output = Self>`；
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
//!   V = leaf 或用户类型）；
//! - 数组/切片：`[T; N]`（leaf / 用户类型）、`&[T]`/`&mut [T]`（只编码）、
//!   `Box<[T], A>`/`Rc<[T], A>`/`Arc<[T], A>`（leaf / 用户类型）；
//! - 包装：`Box<T>`/`Box<T, A>`/`Rc<T>`/`Arc<T>`（leaf / 用户类型）；
//! - 嵌套容器一层：`Vec<Vec<T>>`、`Vec<Option<Vec<T>>>`、
//!   `Option<Vec<Vec<T>>>`、`BTreeMap/HashMap<K, Vec<T>>`；
//! - 嵌套用户类型：struct 字段与 enum payload（newtype / tuple 元素 / struct
//!   variant 字段）可以是另一个同样派生了本宏的用户类型；父机以泛型静态子机
//!   组合（无 `dyn`、无堆分配），子机构造通过用户类型的 `denco_decoder` /
//!   `denco_encoder` 入口完成，因此生成物始终无需被命名；
//! - allocator 投影：`Vec<T, A>`、`String<A>`、`Box<T, A>`/owned 切片 allocator
//!   与 allocator 泛型用户类型 `Foo<A: Allocator + Default>`（解码侧补
//!   `Default`，编码侧只要求 `Allocator`）；
//! - `#[denco(default)]` / `#[denco(skip)]`（struct 字段）。
//!
//! # 暂不支持
//!
//! - enum payload / tuple struct 的容器型元素（`Vec`/数组/切片/map/包装）；
//! - 更深嵌套容器、内层非 `Vec`、内层元素 `Option`、`Option<map/array>`、
//!   map 作为序列元素（详见
//!   `dev-notes/2026-12-05-p2-containers-and-allocator.md` §2.4）；
//! - `&[T]` / `&mut [T]` 的解码（P3 arena/借用输出）；
//! - Rc/Arc 与 BTree* 的自定义 allocator（nightly `allocator_ext`/
//!   `btreemap_alloc`，P3）；
//! - tuple struct、union、`where` 子句、非 allocator 的泛型参数；
//! - String 字段须写成路径最后一段为 `String` 的类型（`abs_str::String`）；
//!   类型别名（如 `use ... as Alias`）在宏看来不是 `String`。
//!
//! 数值范围检查、wire 映射由格式 crate 的 token 层负责；本 crate 只产出
//! `abs_denco::message` 的语义动作/事件。
//!
//! 生成物最多 64 个字段（seen 位图）。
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
//! - `#[denco(skip)]`：字段不出现在 wire 上，值取 `Default::default()`。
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

mod decode_;
mod encode_;
mod schema_;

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
