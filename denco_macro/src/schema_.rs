//! derive 输入解析：把用户类型 + `#[denco(...)]` 属性解析成格式无关的 schema。
//!
//! 本模块只做「Rust 类型/属性 → schema」的翻译，不生成任何代码：
//!
//! - struct：具名字段；字段 presence（required / optional / default / skip）、
//!   wire 形态（leaf / leaf 序列 / 嵌套用户类型）与规范名/别名/tag；
//! - enum：unit / newtype / tuple / struct 四种 variant；
//! - tag：显式 tag 优先，其余按 FNV-1a32 + 截断 + salt rehash 解决碰撞。
//!
//! 生成侧消费者见 `decode_` / `encode_`。

use zyn::{
    proc_macro2::TokenStream as TokenStream2,
    quote::{format_ident, quote},
    syn::{
        Attribute, Data, DeriveInput, Error, Field, Fields, GenericArgument, Ident, LitInt, LitStr,
        PathArguments, Result, Type, meta::ParseNestedMeta,
    },
};

use crate::wire_::{ElemPosition, Node, node_from_flat_, project_flat_, same_allocator_kind_};

/// 类型级 tag 宽度（与 `abs_denco::message::TagWidth` 对应）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SchemaTagWidth {
    U16,
    U32,
}

impl SchemaTagWidth {
    /// 截断 tag 用的掩码。
    pub(crate) fn mask(self) -> u32 {
        match self {
            SchemaTagWidth::U16 => 0xffffu32,
            SchemaTagWidth::U32 => 0xffff_ffffu32,
        }
    }

    /// 生成 `TagWidth` 的值表达式。
    pub(crate) fn tokens(self) -> TokenStream2 {
        match self {
            SchemaTagWidth::U16 => quote!(::abs_denco::message::TagWidth::U16),
            SchemaTagWidth::U32 => quote!(::abs_denco::message::TagWidth::U32),
        }
    }
}

/// 容器 allocator 的类型来源。
///
/// derive 生成物的每个分配点需要区分三种情况：
///
/// - [`AllocatorKind::None`]：类型没有显式 allocator 实参（`Vec<T>` / `Box<T>`），
///   生成物用 `Global`；
/// - [`AllocatorKind::Param`]：allocator 实参是本类型声明的 allocator 类型参数
///   （`Vec<T, A>`、`abs_str::String<A>`），生成物经隐藏的 `AllocProvider` 取值
///   （旧入口 `DefaultProvider`、新入口 `ValueProvider`）；
/// - [`AllocatorKind::Concrete`]：allocator 实参是具体类型（`Vec<T, TestAlloc>`），
///   继续用 `<Ty as Default>::default()`（P3 明确不覆盖具体 allocator 字段）。
#[derive(Clone, Debug)]
pub(crate) enum AllocatorKind {
    /// 没有显式 allocator 实参（用 `Global`）。
    None,
    /// allocator 实参是本类型声明的第 `index` 个 allocator 类型参数（`ident`）。
    Param {
        /// allocator 类型参数的 ident（`A`）。
        ident: Ident,
        /// 该参数在类型声明泛型参数中的 allocator 序号（从 0 开始）。
        index: usize,
    },
    /// allocator 实参是具体类型（生成物用 `<Ty as Default>::default()`）。
    Concrete(Type),
}

impl AllocatorKind {
    /// 是否没有显式 allocator（用 `Global`）。
    pub(crate) fn is_none_(&self) -> bool {
        matches!(self, AllocatorKind::None)
    }

    /// 作为容器类型 allocator 实参的 tokens（`Global` / `A` / 具体类型路径）。
    pub(crate) fn type_tokens_(&self) -> TokenStream2 {
        match self {
            AllocatorKind::None => quote! { ::abs_denco::allocator::Global },
            AllocatorKind::Param { ident, .. } => quote! { #ident },
            AllocatorKind::Concrete(ty) => quote! { #ty },
        }
    }

    /// 在 parser 的 `on_event`（有 `self`）里构造 allocator 值。
    ///
    /// `Param` 分支用隐藏 provider 的 UFCS 调用（`P: AllocProvider<A>` 的 `P` 与
    /// `A` 都在 parser 泛型作用域内），因此不需要在生成物里导入 provider trait。
    pub(crate) fn alloc_value_self_(&self) -> TokenStream2 {
        match self {
            AllocatorKind::None => quote! { ::abs_denco::allocator::Global },
            AllocatorKind::Param { ident, index } => {
                let provider = provider_generic_ident_(*index);
                let field = provider_field_ident_(*index);
                quote! {
                    <#provider as ::abs_denco::message::__alloc::AllocProvider<#ident>>::alloc(
                        &self.#field,
                    )
                }
            }
            AllocatorKind::Concrete(ty) => {
                quote! { <#ty as ::core::default::Default>::default() }
            }
        }
    }

    /// 在 parser 的 `new_`（provider 形参在作用域内）里构造 allocator 值。
    pub(crate) fn alloc_value_new_(&self) -> TokenStream2 {
        match self {
            AllocatorKind::None => quote! { ::abs_denco::allocator::Global },
            AllocatorKind::Param { ident, index } => {
                let provider = provider_generic_ident_(*index);
                let param = provider_param_ident_(*index);
                quote! {
                    <#provider as ::abs_denco::message::__alloc::AllocProvider<#ident>>::alloc(
                        &#param,
                    )
                }
            }
            AllocatorKind::Concrete(ty) => {
                quote! { <#ty as ::core::default::Default>::default() }
            }
        }
    }
}

/// provider 的 parser 泛型参数名（`__P_0`）。
pub(crate) fn provider_generic_ident_(index: usize) -> Ident {
    format_ident!("__P_{}", index)
}

/// provider 的 parser 字段名（`__provider_0_`）。
pub(crate) fn provider_field_ident_(index: usize) -> Ident {
    format_ident!("__provider_{}_", index)
}

/// provider 的 parser `new_` 形参名（`__provider_0`）。
pub(crate) fn provider_param_ident_(index: usize) -> Ident {
    format_ident!("__provider_{}", index)
}

/// 解码生成的上下文：只依赖类型声明，用来把「字段/元素声明类型」分类成
/// [`AllocatorKind`]（例如 `abs_str::String<A>` 的 allocator 实参）。
///
/// 生成物里 `FieldSchema::allocator` 只记录**容器外层**的 allocator；元素类型的
/// 自身 allocator（`Vec<abs_str::String<A>, A>` 的 `String<A>`）需要按声明类型
/// 单独分类，否则会误用外层 allocator（`Vec<std::string::String, A>` 这种组合下
/// 二者不同）。
pub(crate) struct AllocContext {
    /// 本类型声明的 allocator 类型参数（按声明顺序）。
    type_params: Vec<Ident>,
}

impl AllocContext {
    /// 从 derive 解析结果构造上下文。
    pub(crate) fn new_(schema: &TypeSchema) -> Self {
        let type_params = schema
            .generics
            .iter()
            .filter_map(|entry| match entry {
                GenericEntry::Type(param) => Some(param.ident.clone()),
                GenericEntry::Lifetime(_) => None,
            })
            .collect();
        AllocContext { type_params }
    }

    /// 把 allocator 实参类型分类（声明参数 → `Param`，否则 `Concrete`）。
    pub(crate) fn classify_allocator_(&self, ty: &Type) -> AllocatorKind {
        classify_allocator_(ty, &self.type_params)
    }

    /// 叶子声明类型**自身**的 allocator（`abs_str::String<A>` → `Param(A)`）。
    ///
    /// 非 `String` 叶子与无 allocator 实参的 `String`（`std::string::String` /
    /// `abs_str::String<Global>` 省略实参）返回 [`AllocatorKind::None`]。入参可以
    /// 是 `Option<叶子>`，内部会先剥掉外层 `Option`。
    pub(crate) fn leaf_allocator_(&self, ty: &Type) -> AllocatorKind {
        let ty = strip_option_ty_(ty);
        let Some(ident) = path_last_ident_(ty) else {
            return AllocatorKind::None;
        };
        if ident != "String" {
            return AllocatorKind::None;
        }
        let Some(args) = path_type_args_(ty) else {
            return AllocatorKind::None;
        };
        match args.as_slice() {
            [allocator] => self.classify_allocator_(allocator),
            _ => AllocatorKind::None,
        }
    }

    /// 借用输出类型唯一的 allocator 参数对应的 [`AllocatorKind`]（`Param`，
    /// index 0）。
    ///
    /// 借用字段（`&'a str` / `&'a [T]` 等）本身没有容器 allocator 实参，解码分配
    /// 直接使用「类型声明的 1 个 allocator 参数」；`expand_decode_` 已保证含借用
    /// 字段的类型恰好有 1 个 allocator 参数。
    pub(crate) fn borrowed_allocator_kind_(&self) -> Option<AllocatorKind> {
        match self.type_params.as_slice() {
            [ident] => Some(AllocatorKind::Param {
                ident: ident.clone(),
                index: 0usize,
            }),
            _ => None,
        }
    }

    /// 第 `index` 个 allocator 类型参数的 ident（P3-5d 内层容器 / S2 子机泛型
    /// 声明用）。
    pub(crate) fn allocator_param_ident_(&self, index: usize) -> Option<&Ident> {
        self.type_params.get(index)
    }

    /// 子用户类型（`Inner<A>` / `Inner<A, B>`）的 allocator 实参对应的 provider
    /// 序号（`[A]` → `[0]`）。
    ///
    /// 无 allocator 实参（`Inner`）返回空，调用方继续走旧的
    /// `<Inner>::denco_decoder(config)`。
    ///
    /// P3-5a 起忽略生命周期实参（`Inner<'a, A>` → `[0]`），使带借用字段的
    /// 用户类型可以作为借用切片的元素（子机走隐藏 provider 入口）。
    pub(crate) fn child_provider_indices_(&self, user_ty: &Type) -> Vec<usize> {
        let Some(args) = path_type_args_types_(user_ty) else {
            return Vec::new();
        };
        args.iter()
            .filter_map(|arg| {
                let ident = path_last_ident_(arg)?;
                self.type_params.iter().position(|param| param == ident)
            })
            .collect()
    }
}

/// 把 allocator 实参类型分类成 [`AllocatorKind`]。
///
/// 实参是本类型声明的 allocator 类型参数 → `Param`；否则是具体类型 → `Concrete`。
fn classify_allocator_(ty: &Type, type_params: &[Ident]) -> AllocatorKind {
    match path_last_ident_(ty) {
        Some(ident) => match type_params.iter().position(|param| param == ident) {
            Some(index) => AllocatorKind::Param {
                ident: ident.clone(),
                index,
            },
            None => AllocatorKind::Concrete(ty.clone()),
        },
        None => AllocatorKind::Concrete(ty.clone()),
    }
}

/// leaf 的语义种类（只覆盖 derive 识别的 Rust 标量/字符串/字节串）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeafKind {
    U8,
    U16,
    U32,
    U64,
    U128,
    I8,
    I16,
    I32,
    I64,
    I128,
    F32,
    F64,
    Bool,
    Char,
    Unit,
    String,
    Bytes,
}

impl LeafKind {
    /// 生成 `TokenKind` 的值表达式。
    pub(crate) fn token_kind(self) -> TokenStream2 {
        match self {
            LeafKind::U8 => quote!(::abs_denco::message::TokenKind::U8),
            LeafKind::U16 => quote!(::abs_denco::message::TokenKind::U16),
            LeafKind::U32 => quote!(::abs_denco::message::TokenKind::U32),
            LeafKind::U64 => quote!(::abs_denco::message::TokenKind::U64),
            LeafKind::U128 => quote!(::abs_denco::message::TokenKind::U128),
            LeafKind::I8 => quote!(::abs_denco::message::TokenKind::I8),
            LeafKind::I16 => quote!(::abs_denco::message::TokenKind::I16),
            LeafKind::I32 => quote!(::abs_denco::message::TokenKind::I32),
            LeafKind::I64 => quote!(::abs_denco::message::TokenKind::I64),
            LeafKind::I128 => quote!(::abs_denco::message::TokenKind::I128),
            LeafKind::F32 => quote!(::abs_denco::message::TokenKind::F32),
            LeafKind::F64 => quote!(::abs_denco::message::TokenKind::F64),
            LeafKind::Bool => quote!(::abs_denco::message::TokenKind::Bool),
            LeafKind::Char => quote!(::abs_denco::message::TokenKind::Char),
            LeafKind::Unit => quote!(::abs_denco::message::TokenKind::Unit),
            LeafKind::String => quote!(::abs_denco::message::TokenKind::String),
            LeafKind::Bytes => quote!(::abs_denco::message::TokenKind::Bytes),
        }
    }

    /// 生成 `ValueRef` 对应载荷变体的值表达式前缀（需要载荷表达式作参数）。
    ///
    /// `Unit` 的载荷是 `Null`，调用方应直接使用 `ValueRef::Null`。
    pub(crate) fn value_variant(self) -> TokenStream2 {
        match self {
            LeafKind::U8 => quote!(::abs_denco::message::ValueRef::U8),
            LeafKind::U16 => quote!(::abs_denco::message::ValueRef::U16),
            LeafKind::U32 => quote!(::abs_denco::message::ValueRef::U32),
            LeafKind::U64 => quote!(::abs_denco::message::ValueRef::U64),
            LeafKind::U128 => quote!(::abs_denco::message::ValueRef::U128),
            LeafKind::I8 => quote!(::abs_denco::message::ValueRef::I8),
            LeafKind::I16 => quote!(::abs_denco::message::ValueRef::I16),
            LeafKind::I32 => quote!(::abs_denco::message::ValueRef::I32),
            LeafKind::I64 => quote!(::abs_denco::message::ValueRef::I64),
            LeafKind::I128 => quote!(::abs_denco::message::ValueRef::I128),
            LeafKind::F32 => quote!(::abs_denco::message::ValueRef::F32),
            LeafKind::F64 => quote!(::abs_denco::message::ValueRef::F64),
            LeafKind::Bool => quote!(::abs_denco::message::ValueRef::Bool),
            LeafKind::Char => quote!(::abs_denco::message::ValueRef::Char),
            LeafKind::String => quote!(::abs_denco::message::ValueRef::String),
            LeafKind::Bytes => quote!(::abs_denco::message::ValueRef::Bytes),
            LeafKind::Unit => quote!(::abs_denco::message::ValueRef::Null),
        }
    }
}

/// 未知长度序列 / 集合的容器种类。
///
/// 这些容器的 wire 表示都是「元素序列」，差别只在解码构造、元素插入方法与
/// 编码时的元素访问方式；`BTreeSet` 额外是集合语义（解码自动去重）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeqContainerKind {
    /// `Vec<T, A>` / `Vec<T>`。
    Vec,
    /// `VecDeque<T, A>` / `VecDeque<T>`。
    VecDeque,
    /// `LinkedList<T, A>` / `LinkedList<T>`。
    LinkedList,
    /// `BinaryHeap<T, A>` / `BinaryHeap<T>`。
    BinaryHeap,
    /// `BTreeSet<T, A>` / `BTreeSet<T>`。
    BTreeSet,
    /// `HashSet<T, S>` / `HashSet<T>`（需要 std；`S` 用 `Default` 构造）。
    HashSet,
}

impl SeqContainerKind {
    /// 是否是集合（元素位置不允许显式 null）。
    pub(crate) fn is_set_(self) -> bool {
        matches!(self, SeqContainerKind::BTreeSet | SeqContainerKind::HashSet)
    }

    /// 容器类型在生成物中的路径。
    pub(crate) fn path_tokens_(self) -> TokenStream2 {
        match self {
            SeqContainerKind::Vec => quote! { ::abs_denco::allocator::Vec },
            SeqContainerKind::VecDeque => quote! { ::abs_denco::allocator::VecDeque },
            SeqContainerKind::LinkedList => quote! { ::abs_denco::allocator::LinkedList },
            SeqContainerKind::BinaryHeap => quote! { ::abs_denco::allocator::BinaryHeap },
            SeqContainerKind::BTreeSet => quote! { ::abs_denco::allocator::BTreeSet },
            SeqContainerKind::HashSet => quote! { ::std::collections::HashSet },
        }
    }

    /// 解码侧「构造空容器」表达式。
    ///
    /// `allocator` 为 [`AllocatorKind::None`] 时用各容器稳定的 `new()`（对 `Vec`
    /// 用 `Vec::new_in(Global)` 亦可，但这里保持与其余容器一致的 `new()`）；
    /// `Param` / `Concrete` 时用 `new_in`（allocator 值由生成物按 provider /
    /// `<Ty as Default>::default()` 构造；集合容器暂不支持 allocator 参数，见
    /// schema 校验）。
    ///
    /// 该表达式生成在 parser 的 `on_event` 内部（`self` 在作用域内）。
    pub(crate) fn new_expr_(&self, allocator: &AllocatorKind) -> TokenStream2 {
        let path = self.path_tokens_();
        if *self == SeqContainerKind::HashSet {
            return quote! { #path::default() };
        }
        match allocator {
            AllocatorKind::None => quote! { #path::new() },
            kind => {
                let alloc = kind.alloc_value_self_();
                quote! { #path::new_in(#alloc) }
            }
        }
    }

    /// 解码侧把元素放进容器的语句。
    pub(crate) fn push_stmt_(self, recv: TokenStream2, element: TokenStream2) -> TokenStream2 {
        match self {
            SeqContainerKind::Vec | SeqContainerKind::BinaryHeap => {
                quote! { #recv.push(#element); }
            }
            SeqContainerKind::VecDeque | SeqContainerKind::LinkedList => {
                quote! { #recv.push_back(#element); }
            }
            SeqContainerKind::BTreeSet | SeqContainerKind::HashSet => {
                quote! { #recv.insert(#element); }
            }
        }
    }

    /// 编码侧按下标取元素引用的表达式。
    ///
    /// 有 `Index<usize>` 的容器直接下标；`LinkedList`/`BinaryHeap`/`BTreeSet`
    /// 用 `iter().nth()`（编码时 offset 单调递增，整体 O(n^2) 但语义正确）。
    pub(crate) fn elem_ref_expr_(
        self,
        seq_expr: TokenStream2,
        offset: TokenStream2,
    ) -> TokenStream2 {
        match self {
            SeqContainerKind::Vec | SeqContainerKind::VecDeque => {
                quote! { &#seq_expr[#offset] }
            }
            SeqContainerKind::LinkedList
            | SeqContainerKind::BinaryHeap
            | SeqContainerKind::BTreeSet
            | SeqContainerKind::HashSet => quote! {
                match #seq_expr.iter().nth(#offset) {
                    ::core::option::Option::Some(__elem) => __elem,
                    ::core::option::Option::None => {
                        return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                    }
                }
            },
        }
    }
}

/// 单值包装容器种类（`Box<T, A>` / `Rc<T>` / `Arc<T>`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WrapperKind {
    /// `Box<T>` / `Box<T, A>`（默认 allocator 为 `Global`）。
    Box,
    /// `Rc<T>`（自定义 allocator 需要 nightly `allocator_ext`，P2 拒绝）。
    Rc,
    /// `Arc<T>`（同上）。
    Arc,
}

impl WrapperKind {
    /// 包装容器的 `new` / `new_in` 路径。
    pub(crate) fn path_tokens_(self) -> TokenStream2 {
        match self {
            WrapperKind::Box => quote! { ::abs_denco::allocator::Box },
            WrapperKind::Rc => quote! { ::abs_denco::allocator::Rc },
            WrapperKind::Arc => quote! { ::abs_denco::allocator::Arc },
        }
    }

    /// 解码侧把解出的值包进容器的表达式。
    ///
    /// 生成在 parser 的 `on_event` 内部（`self` 在作用域内）；`allocator` 是
    /// 包装容器自身的 allocator（`Box<T, A>` 的 `A`）。`Rc` / `Arc` 的自定义
    /// allocator 已被 schema 拒绝，因此只有 `Box` 会用到 `new_in`。
    pub(crate) fn wrap_expr_(
        &self,
        value: TokenStream2,
        allocator: &AllocatorKind,
    ) -> TokenStream2 {
        let path = self.path_tokens_();
        match self {
            WrapperKind::Box => match allocator {
                AllocatorKind::None => quote! { #path::new(#value) },
                kind => {
                    let alloc = kind.alloc_value_self_();
                    quote! { #path::new_in(#value, #alloc) }
                }
            },
            WrapperKind::Rc | WrapperKind::Arc => quote! { #path::new(#value) },
        }
    }
}

/// 自由 map 容器种类（运行时任意 key 的 map）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MapContainerKind {
    /// `BTreeMap<K, V>`（默认 allocator；`BTreeMap<K, V, A>` 的自定义
    /// allocator 仍是 nightly `btreemap_alloc`，留 P3）。
    BTreeMap,
    /// `HashMap<K, V, S>` / `HashMap<K, V>`（需要 std；`S` 用 `Default` 构造）。
    HashMap,
}

impl MapContainerKind {
    /// 容器类型在生成物中的路径。
    pub(crate) fn path_tokens_(self) -> TokenStream2 {
        match self {
            MapContainerKind::BTreeMap => quote! { ::abs_denco::allocator::BTreeMap },
            MapContainerKind::HashMap => quote! { ::std::collections::HashMap },
        }
    }

    /// 解码侧「构造空 map」表达式。
    pub(crate) fn new_expr_(self) -> TokenStream2 {
        let path = self.path_tokens_();
        match self {
            MapContainerKind::BTreeMap => quote! { #path::new() },
            MapContainerKind::HashMap => quote! { #path::default() },
        }
    }

    /// 解码侧插入 entry 的语句。
    pub(crate) fn insert_stmt_(
        self,
        recv: TokenStream2,
        key: TokenStream2,
        value: TokenStream2,
    ) -> TokenStream2 {
        match self {
            MapContainerKind::BTreeMap | MapContainerKind::HashMap => {
                quote! { #recv.insert(#key, #value); }
            }
        }
    }
}

/// 判断 leaf kind 是否可作为自由 map 的 key。
pub(crate) fn is_map_key_kind_(kind: LeafKind) -> bool {
    matches!(
        kind,
        LeafKind::String
            | LeafKind::U8
            | LeafKind::U16
            | LeafKind::U32
            | LeafKind::U64
            | LeafKind::U128
            | LeafKind::I8
            | LeafKind::I16
            | LeafKind::I32
            | LeafKind::I64
            | LeafKind::I128
    )
}

/// 内联序列（嵌套容器）的元素形态。
///
/// 用于 `Vec<Vec<T>>` / `Vec<Option<Vec<T>>>` / `BTreeMap<K, Vec<T>>` 的内层
/// 序列：内层元素可以是 leaf，也可以是已派生用户类型；内层容器种类与内层
/// 元素 `Option` 由 `NestedSeq` / `MapNestedSeq` 的
/// `inner_container` / `inner_elem_optional` 表达。三层及以上嵌套不支持。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NestedInnerElem {
    /// leaf 元素。
    Leaf(LeafKind),
    /// 已派生用户类型元素。
    User,
}

/// owned 切片容器种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnedSliceContainer {
    /// `Box<[T], A>`。
    Box,
    /// `Rc<[T], A>`。
    Rc,
    /// `Arc<[T], A>`。
    Arc,
}

/// 嵌套位置上的借用 leaf 形态（P3-5b）。
///
/// 只覆盖「即时拷贝」类借用 leaf（`&'a str` / `&'a [u8]` / `&'a mut [u8]`）：
/// 解码用 `copy_str_in` / `copy_bytes_in` / `copy_slice_mut_in` 直接拷贝进 arena，
/// 不需要累积缓冲。`&'a [T]`（非 u8，元素为序列）作为容器/数组/包装元素需要
/// 每个元素单独累积，属后续阶段（schema 仍拒绝）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BorrowedLeaf {
    /// `&'a str`。
    Str,
    /// `&'a [u8]` / `&'a mut [u8]`。
    Bytes {
        /// 是否为 `&'a mut [u8]`。
        mutable: bool,
    },
}

impl BorrowedLeaf {
    /// wire 上的 leaf kind（String / Bytes）。
    pub(crate) fn leaf_kind_(self) -> LeafKind {
        match self {
            BorrowedLeaf::Str => LeafKind::String,
            BorrowedLeaf::Bytes { .. } => LeafKind::Bytes,
        }
    }
}

/// 序列元素的自由 map value 形态（`Vec<BTreeMap<K, V>>` 的 `V`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MapElemValue {
    /// value 是 leaf（`BTreeMap<K, u64>` 等）。
    Leaf(LeafKind),
    /// value 是已派生用户类型（`BTreeMap<K, Inner>`）。
    User,
}

/// 字段在 wire 上的形态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WireShape {
    /// 单个叶子值。
    Leaf(LeafKind),
    /// 未知长度序列，元素是 leaf（`Vec<T>` / `VecDeque<T>` / `BTreeSet<T>` 等
    /// 与它们的 `Option` 元素形式）。
    VecLeaf {
        /// 容器种类。
        container: SeqContainerKind,
        /// 元素 kind。
        kind: LeafKind,
        /// 元素类型是否 `Option<T>`（元素位置接受显式 null）。
        elem_optional: bool,
    },
    /// 未知长度序列，元素是已派生用户类型（`Vec<Inner>` /
    /// `VecDeque<Inner>` / `BTreeSet<Inner>` 等与它们的 `Option` 元素形式）。
    VecUser {
        /// 容器种类。
        container: SeqContainerKind,
        /// 元素类型是否 `Option<Inner>`（元素位置接受容器显式 null）。
        elem_optional: bool,
    },
    /// 嵌套内联序列（`Vec<Vec<T>>` / `Vec<Option<Vec<T>>>` /
    /// `Vec<VecDeque<T>>` 等）：外层是未知长度序列，元素是内联的序列容器
    /// （`T` 为 leaf 或已派生用户类型）。
    ///
    /// 内层容器种类由 `inner_container` 表达、内层元素可以是 `Option<...>`；
    /// wire 上是「数组的数组」，解码用 `ElemKind::Seq` 读内层数组头，然后在同一
    /// parser 内枚举内层元素（不构造子机；内层用户类型元素才复用子机槽）。
    /// 三层及以上嵌套暂不支持。
    NestedSeq {
        /// 外层容器种类。
        container: SeqContainerKind,
        /// 外层元素类型是否 `Option<内层序列>`（元素位置接受容器显式 null）。
        elem_optional: bool,
        /// 内层容器种类（`Vec` / `VecDeque` / `LinkedList` / 集合等）。
        inner_container: SeqContainerKind,
        /// 内层元素类型是否 `Option<...>`（内层元素位置接受显式 null）。
        inner_elem_optional: bool,
        /// 内层序列的元素形态。
        inner: NestedInnerElem,
    },
    /// 序列元素是自由 map（`Vec<BTreeMap<K, V>>` / `Vec<Option<BTreeMap<K, V>>>`）。
    ///
    /// wire 上是「map 的数组」：外层未知长度序列，每个元素是普通 map 头；
    /// 解码用 `ElemKind::Map` 让 token 层读 map 头，然后在同一 parser 内枚举
    /// entry（leaf value 直接插入，用户类型 value 复用子机槽）。
    VecMap {
        /// 外层容器种类（只允许 `Vec` / `VecDeque` / `LinkedList`）。
        container: SeqContainerKind,
        /// 外层元素类型是否 `Option<Map>`（元素位置接受容器显式 null）。
        elem_optional: bool,
        /// map 容器种类。
        map: MapContainerKind,
        /// key 的叶子 kind（只允许 String 与整数 kind）。
        key: LeafKind,
        /// value 形态。
        value: MapElemValue,
    },
    /// 定长数组 `[T; N]`，元素是 leaf。wire 上是定长数组。
    ArrayLeaf {
        /// 元素 kind。
        kind: LeafKind,
        /// 数组长度（要求字面量，生成物用常量长度填充）。
        len: usize,
    },
    /// 定长数组 `[T; N]`，元素是已派生用户类型（固定 arity，逐个元素子机）。
    ArrayUser {
        /// 数组长度（要求字面量）。
        len: usize,
    },
    /// 借用 leaf 切片 `&'a [T]` / `&'a mut [T]`（元素是 leaf，`T != u8`）。
    ///
    /// 编码复用序列写出；解码（P3-4）增量累积到 `Vec<T, A>` 后
    /// `into_boxed_slice() → Box::leak` 得到 `&'a [T]` / `&'a mut [T]`（arena
    /// 语义）。命名生命周期与 allocator 参数约束见 `analyze_type_`。
    BorrowedSliceLeaf {
        /// 元素 kind。
        kind: LeafKind,
        /// 是否为 `&'a mut [T]`。
        mutable: bool,
    },
    /// 借用字节切片 `&'a [u8]` / `&'a mut [u8]`：wire 上是 Bytes（JSON 数字
    /// 数组 / MP bin），与 `Vec<u8>` 的约定一致。
    ///
    /// 编码直接借出字节；解码（P3-3）用 `copy_bytes_in` /
    /// `copy_slice_mut_in` 即时拷贝到 arena。
    BorrowedBytes {
        /// 是否为 `&'a mut [u8]`。
        mutable: bool,
    },
    /// 借用字符串 `&'a str`：wire 上是 String leaf；解码（P3-3）用
    /// `copy_str_in` 即时拷贝到 arena。
    BorrowedStr,
    /// 序列元素是借用 leaf（`Vec<&'a str>` / `Vec<Option<&'a str>>` /
    /// `Vec<&'a [u8]>` / `Vec<&'a mut [u8]>`）。
    ///
    /// wire 与 `Vec<String>` / `Vec<Vec<u8>>` 一致（元素按 String / Bytes leaf）；
    /// 解码时每个元素用 arena 拷贝（容器自身的 allocator 与 arena allocator 是
    /// 两个独立概念）。P3-5b。
    VecBorrowedLeaf {
        /// 容器种类。
        container: SeqContainerKind,
        /// 元素的借用 leaf 形态。
        elem: BorrowedLeaf,
        /// 元素是否 `Option<借用 leaf>`（元素位置接受显式 null）。
        elem_optional: bool,
    },
    /// 定长数组元素是借用 leaf（`[&'a str; N]` / `[&'a mut [u8]; N]`）。P3-5b。
    ArrayBorrowedLeaf {
        /// 元素的借用 leaf 形态。
        elem: BorrowedLeaf,
        /// 数组长度（要求字面量）。
        len: usize,
    },
    /// 单值包装容器内部是借用 leaf（`Box<&'a str>` / `Arc<&'a [u8]>`）。
    /// P3-5b。
    WrappedBorrowedLeaf {
        /// 包装容器种类。
        container: WrapperKind,
        /// 元素的借用 leaf 形态。
        elem: BorrowedLeaf,
    },
    /// owned 切片容器 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>`（元素 leaf；
    /// `T = u8` 时映射 Bytes）。
    OwnedSlice {
        /// 容器种类。
        container: OwnedSliceContainer,
        /// 元素 kind（`u8` 元素为 `Bytes`）。
        kind: LeafKind,
    },
    /// owned 切片容器，元素是已派生用户类型。
    OwnedSliceUser {
        /// 容器种类。
        container: OwnedSliceContainer,
    },
    /// 借入切片 `&[T]` / `&mut [T]`，元素是已派生用户类型。
    ///
    /// 编码复用序列写出（P2 已支持）；解码（P3-5a）复用 `Vec<Inner, A>` 子机，
    /// `SeqEnd` 后 `into_boxed_slice() → Box::leak` 得到 `&'a [Inner]` /
    /// `&'a mut [Inner]`。命名生命周期与 allocator 参数约束见 `analyze_type_`。
    SliceUser {
        /// 是否为 `&'a mut [Inner]`。
        mutable: bool,
    },
    /// 单值包装容器，内部是 leaf（`Box<T>` / `Rc<T>` / `Arc<T>`）。
    WrappedLeaf {
        /// 包装容器种类。
        container: WrapperKind,
        /// 元素的叶子 kind。
        kind: LeafKind,
    },
    /// 单值包装容器，内部是已派生用户类型。
    WrappedUser {
        /// 包装容器种类。
        container: WrapperKind,
    },
    /// 自由 map，key 与 value 都是 leaf（`BTreeMap<K, V>` 的 leaf 组合）。
    MapLeaf {
        /// 容器种类。
        container: MapContainerKind,
        /// key 的叶子 kind（只允许 String 与整数 kind）。
        key: LeafKind,
        /// value 的叶子 kind。
        value: LeafKind,
    },
    /// 自由 map，key 是 leaf、value 是已派生用户类型。
    MapUser {
        /// 容器种类。
        container: MapContainerKind,
        /// key 的叶子 kind（只允许 String 与整数 kind）。
        key: LeafKind,
    },
    /// 自由 map，value 是内联序列（`BTreeMap<K, Vec<T>>`）：wire 上 entry 的
    /// value 是数组，解码在同一 parser 内枚举内层元素。
    MapNestedSeq {
        /// 容器种类。
        container: MapContainerKind,
        /// key 的叶子 kind（只允许 String 与整数 kind）。
        key: LeafKind,
        /// 内层容器种类（`Vec` / `VecDeque` / `LinkedList` / 集合等）。
        inner_container: SeqContainerKind,
        /// 内层元素类型是否 `Option<...>`（内层元素位置接受显式 null）。
        inner_elem_optional: bool,
        /// 内层序列的元素形态。
        inner: NestedInnerElem,
    },
    /// 嵌套用户类型（子状态机由 derive 生成的 `denco_decoder`/`denco_encoder`
    /// 提供）。
    UserType,
}

impl WireShape {
    /// 是否是借用输出形态（`&'a str` / `&'a [u8]` / `&'a [T]` / `&'a mut [T]` /
    /// `&'a [Inner]` / `&'a mut [Inner]`）。
    ///
    /// 含借用形态的类型在解码侧必须恰好声明 1 个 allocator 类型参数作为 arena，
    /// 并生成 `A: 'l` 约束；`SliceUser`（用户类型元素借用切片）自 P3-5a 起纳入。
    pub(crate) fn is_borrowed_(&self) -> bool {
        matches!(
            self,
            WireShape::BorrowedStr
                | WireShape::BorrowedBytes { .. }
                | WireShape::BorrowedSliceLeaf { .. }
                | WireShape::SliceUser { .. }
                | WireShape::VecBorrowedLeaf { .. }
                | WireShape::ArrayBorrowedLeaf { .. }
                | WireShape::WrappedBorrowedLeaf { .. }
        )
    }
}

/// 字段 presence。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Presence {
    /// 必须出现（缺失报 `MissingField`）。
    Required,
    /// 字段类型是 `Option<T>`（Absent 时缺省、Null 时可写 null）。
    Optional,
    /// `#[denco(default)]`：可缺省，缺省填 `Default::default()`；编码总是写出。
    Default,
    /// `#[denco(skip)]`：不在 wire 上出现，值为 `Default::default()`。
    Skipped,
}

/// 单个字段的 schema。
pub(crate) struct FieldSchema {
    /// 字段标识符。
    pub ident: Ident,
    /// 字段的 Rust 类型（生成槽类型/用户值访问用）。
    pub ty: Type,
    /// 规范名（rename 后）。
    pub name: String,
    /// 解码时额外接受的别名。
    pub aliases: Vec<String>,
    /// 最终 tag（显式或 FNV-1a32 + rehash 计算）。
    pub tag: u32,
    /// presence。
    pub presence: Presence,
    /// wire 形态。
    pub wire: WireShape,
    /// 容器 allocator 的类型来源（`Vec<T, A>` / `Vec<u8, A>` / owned 切片容器
    /// 的第二个实参）；见 [`AllocatorKind`]。
    pub allocator: AllocatorKind,
    /// 内层容器的 allocator（P3-5d：`Vec<Vec<T, A>>` / `BTreeMap<K, Vec<T, A>>`
    /// 的内层显式 allocator；非嵌套容器为 `None`）。
    pub inner_allocator: Option<AllocatorKind>,
    /// 递归 wire 树（S1 起是内部单一表示；`decode_` / `encode_` 在 S1 仍消费
    /// 上面的扁平 [`WireShape`] 投影，行为零变化）。
    ///
    /// S1 只写入并经 [`analyzed_node_`] 断言与扁平投影一致；S2 起子机生成器从
    /// 该树取位置 / allocator / 借用语义。
    #[allow(dead_code)]
    pub node: Node,
    /// 字段在声明顺序中的下标。
    pub index: usize,
}

/// struct 字段表。
pub(crate) struct StructSchema {
    /// 字段（含 `skip` 字段；生成侧按 presence 过滤）。
    pub fields: Vec<FieldSchema>,
}

/// enum payload 中的一个元素（newtype 单值 / tuple 元素）。
pub(crate) struct PayloadElement {
    /// 元素 Rust 类型（槽与用户值访问用）。
    pub ty: Type,
    /// wire 形态。
    pub wire: WireShape,
    /// 容器 allocator 的类型来源（同 [`FieldSchema::allocator`]）。
    pub allocator: AllocatorKind,
    /// 递归 wire 树（S1 起是内部单一表示；生成器仍消费扁平 `wire`）。
    ///
    /// S2 起 enum payload 子机从该树取位置 / allocator / 借用语义。
    #[allow(dead_code)]
    pub node: Node,
}

/// enum variant 的 payload 形态。
///
/// 该枚举只在宏展开期短暂存在（解析后立即转 token 流），变体大小差异没有运行时
/// 意义，因此允许 `large_enum_variant`。
#[allow(clippy::large_enum_variant)]
pub(crate) enum VariantShape {
    /// `Variant`（unit）。wire 上是 `[tag, nil]`。
    Unit,
    /// `Variant(T)`（newtype）。wire 上是 `[tag, value]`（`T = Vec<leaf>` 时
    /// value 是数组）。
    Newtype(PayloadElement),
    /// `Variant(T0, T1, ...)`（tuple）。wire 上是 `[tag, [v0, v1, ...]]`。
    Tuple(Vec<PayloadElement>),
    /// `Variant { a: T, ... }`（struct）。wire 上是 `[tag, {field: value}]`。
    Struct(StructSchema),
}

/// 单个 enum variant。
pub(crate) struct VariantSchema {
    /// variant 标识符。
    pub ident: Ident,
    /// variant 规范名（rename 后）。
    pub name: String,
    /// 解码时额外接受的名字。
    pub aliases: Vec<String>,
    /// variant tag。
    pub tag: u32,
    /// payload 形态。
    pub shape: VariantShape,
}

/// enum 的 variant 表。
pub(crate) struct EnumSchema {
    /// variant 列表。
    pub variants: Vec<VariantSchema>,
}

/// 用户类型整体 schema。
pub(crate) enum TypeShape {
    /// 具名字段 struct。
    Struct(StructSchema),
    /// enum。
    Enum(EnumSchema),
}

/// 用户类型的一个泛型参数（按声明顺序保存）。
///
/// P2 起只允许生命周期参数与 allocator 类类型参数（`A: Allocator`）；const
/// 参数与其它类型参数在 [`parse_schema_`] 中拒绝。
///
/// 该枚举只在宏展开期短暂存在，变体大小差异没有运行时意义，因此允许
/// `large_enum_variant`。
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub(crate) enum GenericEntry {
    /// 生命周期参数（借用/切片编码使用）。
    Lifetime(zyn::syn::LifetimeParam),
    /// 类型参数；P2 只接受 `A: Allocator` 形式的 allocator 参数。
    Type(zyn::syn::TypeParam),
}

impl GenericEntry {
    /// 该参数在 `impl<...>` 声明位置的 tokens。
    ///
    /// 类型参数只补框架需要的 `Allocator` 约束（P3 起 `Default` 不再出现在
    /// parser/入口的 impl 泛型上，而是下放到旧入口方法的 `where`，见
    /// [`TypeSchema::allocator_default_bounds_`]）。
    pub(crate) fn impl_param_tokens_(&self) -> TokenStream2 {
        match self {
            GenericEntry::Lifetime(lifetime) => quote! { #lifetime },
            GenericEntry::Type(param) => {
                let ident = &param.ident;
                // 用户类型声明上的约束必须原样转发（否则 `Foo<A>` 不满足自身
                // 声明）；再补框架需要的 `Allocator`。
                let declared: Vec<TokenStream2> =
                    param.bounds.iter().map(|bound| quote! { #bound }).collect();
                quote! {
                    #ident: #(#declared +)* ::core::alloc::Allocator
                }
            }
        }
    }

    /// 该参数作为泛型实参（`'a` / `A`）的 tokens。
    pub(crate) fn arg_tokens_(&self) -> TokenStream2 {
        match self {
            GenericEntry::Lifetime(lifetime) => {
                let lifetime = &lifetime.lifetime;
                quote! { #lifetime }
            }
            GenericEntry::Type(param) => {
                let ident = &param.ident;
                quote! { #ident }
            }
        }
    }
}

/// derive 解析结果。
pub(crate) struct TypeSchema {
    /// 用户类型名。
    pub ident: Ident,
    /// 用户类型的泛型参数（P2 起允许生命周期与 allocator 类类型参数）。
    pub generics: Vec<GenericEntry>,
    /// 类型级 tag 宽度。
    pub tag_width: SchemaTagWidth,
    /// 解码入口方法名。
    pub decoder_name: Ident,
    /// 编码入口方法名。
    pub encoder_name: Ident,
    /// 类型形态。
    pub shape: TypeShape,
}

impl TypeSchema {
    /// 用户类型名带泛型实参的写法（`Foo` 或 `Foo<'a, A>`）。
    ///
    /// 用于生成物中的槽类型、`finish` 返回类型与 `impl` 目标类型。
    pub(crate) fn self_ty_tokens_(&self) -> TokenStream2 {
        let ident = &self.ident;
        if self.generics.is_empty() {
            return quote! { #ident };
        }
        let args: Vec<TokenStream2> = self
            .generics
            .iter()
            .map(|entry| entry.arg_tokens_())
            .collect();
        quote! { #ident<#(#args),*> }
    }

    /// 类型是否含借用输出字段（`&'a str` / `&'a [u8]` / `&'a [T]` / `&'a mut [T]`）。
    ///
    /// 解码侧据此要求「恰 1 个 allocator 类型参数」（arena handle）并生成
    /// `A: 'l` 约束；编码侧不需要 allocator。
    pub(crate) fn has_borrowed_(&self) -> bool {
        match &self.shape {
            TypeShape::Struct(struct_schema) => struct_has_borrowed_(struct_schema),
            TypeShape::Enum(enum_schema) => {
                enum_schema
                    .variants
                    .iter()
                    .any(|variant| match &variant.shape {
                        VariantShape::Unit => false,
                        VariantShape::Newtype(element) => element.wire.is_borrowed_(),
                        VariantShape::Tuple(elements) => {
                            elements.iter().any(|element| element.wire.is_borrowed_())
                        }
                        VariantShape::Struct(struct_schema) => struct_has_borrowed_(struct_schema),
                    })
            }
        }
    }

    /// 本类型声明的 allocator 类型参数的 idents（按声明顺序）。
    ///
    /// `parse_schema_` 只接受带 `Allocator` 约束的类型泛型参数，因此每个 `Type`
    /// 条目都是 allocator 参数。
    pub(crate) fn allocator_params_(&self) -> Vec<&Ident> {
        self.generics
            .iter()
            .filter_map(|entry| match entry {
                GenericEntry::Type(param) => Some(&param.ident),
                GenericEntry::Lifetime(_) => None,
            })
            .collect()
    }

    /// 解码 parser 的 provider 泛型参数（每个 allocator 参数一个）。
    ///
    /// 形状：`__P_A: AllocProvider<A> + Clone`。`Clone` 供 parser 把同一个
    /// provider 分发给子机与工厂闭包。
    pub(crate) fn decode_provider_params_(&self) -> Vec<TokenStream2> {
        self.allocator_params_()
            .into_iter()
            .enumerate()
            .map(|(index, allocator)| {
                let provider = provider_generic_ident_(index);
                quote! {
                    #provider: ::abs_denco::message::__alloc::AllocProvider<#allocator>
                        + ::core::clone::Clone
                }
            })
            .collect()
    }

    /// 解码 parser 的 provider 泛型实参 idents。
    pub(crate) fn decode_provider_args_(&self) -> Vec<Ident> {
        (0usize..self.allocator_params_().len())
            .map(provider_generic_ident_)
            .collect()
    }

    /// 解码 parser 的 `impl<...>` 泛型参数：用户泛型（类型参数只补 `Allocator`，
    /// 不再补 `Default`）+ provider 泛型。
    ///
    /// `Default` 只在旧入口方法的 `where` 子句出现（见
    /// [`TypeSchema::allocator_default_bounds_`]），因此 arena 类型（无 `Default`）
    /// 也能用于隐藏的新入口。
    pub(crate) fn decode_machine_params_(&self) -> Vec<TokenStream2> {
        self.generics
            .iter()
            .map(|entry| entry.impl_param_tokens_())
            .chain(self.decode_provider_params_())
            .collect()
    }

    /// 解码 parser 的泛型实参（用户泛型实参 + provider idents）。
    pub(crate) fn decode_machine_args_(&self) -> Vec<TokenStream2> {
        self.generic_args_()
            .into_iter()
            .chain(
                self.decode_provider_args_()
                    .into_iter()
                    .map(|ident| quote! { #ident }),
            )
            .collect()
    }

    /// decode 入口 inherent impl 的泛型参数：用户泛型，类型参数只要求
    /// `Allocator`（`Default` 下放到旧入口方法，`Clone` 只由新入口要求）。
    pub(crate) fn decode_entry_impl_params_(&self) -> Vec<TokenStream2> {
        self.generics
            .iter()
            .map(|entry| entry.impl_param_tokens_())
            .collect()
    }

    /// 旧入口 `denco_decoder` 的 `A: Default` 约束。
    pub(crate) fn allocator_default_bounds_(&self) -> Vec<TokenStream2> {
        self.allocator_params_()
            .into_iter()
            .map(|allocator| quote! { #allocator: ::core::default::Default })
            .collect()
    }

    /// 保守的 allocator 生命周期约束：只要类型同时声明了生命周期与 allocator
    /// 参数，就对每个组合生成 `A: 'l`。
    ///
    /// P3 借用输出（`&'a str` / `&'a [T]`）用 `Box::leak::<'a>` 需要该约束；
    /// 父类型无法静态得知跨 crate 子机是否有借用字段，因此按「有生命周期 +
    /// 有 allocator 参数」保守补齐（P2 的 Decode 类型没有这种组合，非破坏）。
    pub(crate) fn allocator_outlives_bounds_(&self) -> Vec<TokenStream2> {
        let lifetimes: Vec<&zyn::syn::Lifetime> = self
            .generics
            .iter()
            .filter_map(|entry| match entry {
                GenericEntry::Lifetime(param) => Some(&param.lifetime),
                GenericEntry::Type(_) => None,
            })
            .collect();
        let allocators = self.allocator_params_();
        let mut bounds = Vec::new();
        for allocator in allocators {
            for lifetime in &lifetimes {
                bounds.push(quote! { #allocator: #lifetime });
            }
        }
        bounds
    }

    /// `impl<...>` 声明位置的泛型参数（编码侧，类型参数只要求 `Allocator`）。
    pub(crate) fn encode_impl_params_(&self) -> Vec<TokenStream2> {
        self.generics
            .iter()
            .map(|entry| entry.impl_param_tokens_())
            .collect()
    }

    /// 泛型实参（`'a` / `A`）的 tokens，用于生成物类型与 RPIT `use<...>`。
    pub(crate) fn generic_args_(&self) -> Vec<TokenStream2> {
        self.generics
            .iter()
            .map(|entry| entry.arg_tokens_())
            .collect()
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 属性解析
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 类型级 `#[denco(...)]` 属性。
struct TypeAttrs {
    tag_width: SchemaTagWidth,
    decoder_name: Option<Ident>,
    encoder_name: Option<Ident>,
}

/// 字段/variant 级 `#[denco(...)]` 属性。
struct FieldAttrs {
    rename: Option<String>,
    aliases: Vec<String>,
    tag: Option<u32>,
    default: bool,
    skip: bool,
}

/// 逐项解析 `#[denco(...)]` 属性列表。
fn for_each_denco_attr_(
    attrs: &[Attribute],
    mut visit: impl FnMut(ParseNestedMeta<'_>) -> Result<()>,
) -> Result<()> {
    for attr in attrs {
        if !attr.path().is_ident("denco") {
            continue;
        }
        attr.parse_nested_meta(&mut visit)?;
    }
    Ok(())
}

/// 解析类型级属性。
fn type_attrs_(attrs: &[Attribute]) -> Result<TypeAttrs> {
    let mut out = TypeAttrs {
        tag_width: SchemaTagWidth::U16,
        decoder_name: None,
        encoder_name: None,
    };
    for_each_denco_attr_(attrs, |meta| {
        if meta.path.is_ident("tag_width") {
            let text: LitStr = meta.value()?.parse()?;
            out.tag_width = match text.value().as_str() {
                "u16" => SchemaTagWidth::U16,
                "u32" => SchemaTagWidth::U32,
                other => {
                    return Err(meta.error(format!(
                        "未知的 tag_width = \"{other}\"；只支持 \"u16\" 或 \"u32\""
                    )));
                }
            };
        } else if meta.path.is_ident("decoder") {
            let text: LitStr = meta.value()?.parse()?;
            out.decoder_name = Some(Ident::new(&text.value(), text.span()));
        } else if meta.path.is_ident("encoder") {
            let text: LitStr = meta.value()?.parse()?;
            out.encoder_name = Some(Ident::new(&text.value(), text.span()));
        } else {
            return Err(meta.error("未知的类型级 denco 属性"));
        }
        Ok(())
    })?;
    Ok(out)
}

/// 解析字段级属性。
fn field_attrs_(attrs: &[Attribute]) -> Result<FieldAttrs> {
    let mut out = FieldAttrs {
        rename: None,
        aliases: Vec::new(),
        tag: None,
        default: false,
        skip: false,
    };
    for_each_denco_attr_(attrs, |meta| {
        if meta.path.is_ident("rename") {
            let text: LitStr = meta.value()?.parse()?;
            out.rename = Some(text.value());
        } else if meta.path.is_ident("alias") {
            let text: LitStr = meta.value()?.parse()?;
            out.aliases.push(text.value());
        } else if meta.path.is_ident("tag") {
            let value: LitInt = meta.value()?.parse()?;
            out.tag = Some(value.base10_parse()?);
        } else if meta.path.is_ident("default") {
            out.default = true;
        } else if meta.path.is_ident("skip") {
            out.skip = true;
        } else {
            return Err(meta.error("未知的字段级 denco 属性"));
        }
        Ok(())
    })?;
    if out.default && out.skip {
        return Err(Error::new(
            zyn::proc_macro2::Span::call_site(),
            "#[denco(default)] 与 #[denco(skip)] 不能同时使用",
        ));
    }
    Ok(out)
}

/// 规范化字段名：去掉原始标识符前缀 `r#`。
fn canonical_name_(ident: &Ident) -> String {
    ident.to_string().trim_start_matches("r#").to_owned()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// tag 计算
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// FNV-1a32 的初值。
const FNV1A32_OFFSET: u32 = 0x811c_9dc5u32;
/// FNV-1a32 的质数。
const FNV1A32_PRIME: u32 = 0x0100_0193u32;

/// 在已有 hash 上继续吸收字节。
fn fnv1a32_update_(hash: u32, bytes: &[u8]) -> u32 {
    let mut hash = hash;
    for &byte in bytes {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(FNV1A32_PRIME);
    }
    hash
}

/// 计算字符串的 FNV-1a32。
fn fnv1a32_(bytes: &[u8]) -> u32 {
    fnv1a32_update_(FNV1A32_OFFSET, bytes)
}

/// 按设计文档 §4.3.1 解析一组名字的 tag。
///
/// 显式 tag 先占位；其余名字按声明顺序取 `FNV-1a32(name) & mask`，碰撞时用
/// `FNV-1a32(name || 0x1F || salt_be32)` 重哈希（salt 从 1 递增）。
fn resolve_tags_(
    width: SchemaTagWidth,
    names: &[String],
    explicit: &[Option<u32>],
) -> Result<Vec<u32>> {
    let mask = width.mask();
    let mut assigned: Vec<Option<u32>> = vec![None; names.len()];
    // 1) 显式 tag 先占位。
    for (index, tag) in explicit.iter().enumerate() {
        let Some(tag) = *tag else { continue };
        if tag > mask {
            return Err(Error::new(
                zyn::proc_macro2::Span::call_site(),
                format!("显式 tag {tag} 超出 tag_width 值域（最大 {mask}）"),
            ));
        }
        for (other_index, other) in assigned.iter().enumerate() {
            if other_index != index && *other == Some(tag) {
                return Err(Error::new(
                    zyn::proc_macro2::Span::call_site(),
                    format!("显式 tag {tag} 重复"),
                ));
            }
        }
        assigned[index] = Some(tag);
    }
    // 2) 其余按声明顺序计算 + rehash。
    for index in 0usize..names.len() {
        if assigned[index].is_some() {
            continue;
        }
        let base = fnv1a32_(names[index].as_bytes());
        let mut salt = 0u32;
        let candidate = loop {
            let candidate = if salt == 0u32 {
                base & mask
            } else {
                let hash = fnv1a32_update_(base, &[0x1fu8]);
                fnv1a32_update_(hash, &salt.to_be_bytes()) & mask
            };
            if !assigned.contains(&Some(candidate)) {
                break candidate;
            }
            salt = salt
                .checked_add(1u32)
                .ok_or_else(|| Error::new(zyn::proc_macro2::Span::call_site(), "tag 值域耗尽"))?;
        };
        assigned[index] = Some(candidate);
    }
    Ok(assigned
        .into_iter()
        .map(|tag| tag.unwrap_or_default())
        .collect())
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 类型分析
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 取路径类型最后一段的名字。
fn path_last_ident_(ty: &Type) -> Option<&Ident> {
    match ty {
        Type::Path(path) => path.path.segments.last().map(|segment| &segment.ident),
        _ => None,
    }
}

/// 取路径类型最后一段的泛型实参（仅类型实参）。
fn path_type_args_(ty: &Type) -> Option<Vec<&Type>> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return Some(Vec::new());
    };
    let mut out = Vec::new();
    for arg in &args.args {
        match arg {
            GenericArgument::Type(ty) => out.push(ty),
            _ => return None,
        }
    }
    Some(out)
}

/// 取路径类型最后一段的类型实参，**忽略生命周期实参**。
///
/// 与 [`path_type_args_`] 的区别：允许 `Inner<'a, A>` 这类「生命周期参数 +
/// allocator 参数」组合（P3-5a 的 `&'a [Inner<'a, A>]` 借用切片元素需要）。
/// 遇到其它非类型实参（const 等）仍返回 `None`，保持「暂不支持带非类型泛型
/// 实参的类型」的清晰报错。
fn path_type_args_types_(ty: &Type) -> Option<Vec<&Type>> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return Some(Vec::new());
    };
    let mut out = Vec::new();
    for arg in &args.args {
        match arg {
            GenericArgument::Type(ty) => out.push(ty),
            GenericArgument::Lifetime(_) => {}
            _ => return None,
        }
    }
    Some(out)
}

/// 判断类型是否为 `u8`。
fn is_u8_(ty: &Type) -> bool {
    matches!(path_last_ident_(ty), Some(ident) if ident == "u8")
}

/// 判断类型是否为 `PhantomData<...>`（`PhantomData` 在 core/std 的末段同名）。
fn is_phantom_data_(ty: &Type) -> bool {
    matches!(path_last_ident_(ty), Some(ident) if ident == "PhantomData")
}

/// 解析定长数组长度（只接受整数字面量）。
pub(crate) fn array_len_(len: &zyn::syn::Expr) -> Result<usize> {
    match len {
        zyn::syn::Expr::Lit(lit) => match &lit.lit {
            zyn::syn::Lit::Int(int) => Ok(int.base10_parse::<usize>()?),
            _ => Err(Error::new_spanned(
                len,
                "denco derive 的数组长度只支持整数字面量",
            )),
        },
        _ => Err(Error::new_spanned(
            len,
            "denco derive 的数组长度只支持整数字面量",
        )),
    }
}

/// 借用字段是否声明为可变引用（`&'a mut ...`；入参可带外层 `Option`）。
pub(crate) fn borrowed_mutable_(ty: &Type) -> bool {
    match strip_option_ty_(ty) {
        Type::Reference(reference) => reference.mutability.is_some(),
        _ => false,
    }
}

/// 借用切片字段（`&'a [T]` / `&'a mut [T]`，可带外层 `Option`）的元素声明类型。
pub(crate) fn borrowed_slice_elem_ty_(ty: &Type) -> Type {
    let ty = strip_option_ty_(ty);
    let Type::Reference(reference) = ty else {
        return ty.clone();
    };
    let Type::Slice(slice) = &*reference.elem else {
        return ty.clone();
    };
    (*slice.elem).clone()
}

/// 定长数组字段（`[T; N]`，可带外层 `Option`）的元素声明类型。
pub(crate) fn array_elem_decl_ty_(ty: &Type) -> Type {
    let ty = strip_option_ty_(ty);
    let Type::Array(array) = ty else {
        return ty.clone();
    };
    (*array.elem).clone()
}

/// struct 字段里是否存在借用输出字段（`#[denco(skip)]` 字段不参与）。
pub(crate) fn struct_has_borrowed_(struct_schema: &StructSchema) -> bool {
    struct_schema
        .fields
        .iter()
        .any(|field| field.presence != Presence::Skipped && field.wire.is_borrowed_())
}

/// 把「借用 leaf」wire 形态（`BorrowedStr` / `BorrowedBytes`）转成
/// [`BorrowedLeaf`]；其它形态返回 `None`。
///
/// P3-5b 的嵌套位置（容器元素 / 数组元素 / 包装内部）用它识别可即时拷贝的
/// 借用元素；`&'a [T]` / `&'a [Inner]`（元素为序列）不属于本 helper 的范围。
pub(crate) fn borrowed_leaf_from_wire_(wire: WireShape) -> Option<BorrowedLeaf> {
    match wire {
        WireShape::BorrowedStr => Some(BorrowedLeaf::Str),
        WireShape::BorrowedBytes { mutable } => Some(BorrowedLeaf::Bytes { mutable }),
        _ => None,
    }
}

/// 借用切片类型 `&'l [T]` / `&'l mut [T]`（可带外层 `Option`）的声明生命周期
/// 与元素类型：返回 `(lifetime, T)`；不是借用切片时返回 `None`。
///
/// 供 P3-5a 生成 `T: 'l` 约束（`Box::leak` 要求 `Box<[T], A>: 'l`，即
/// `T: 'l` 且 `A: 'l`；后者由 [`TypeSchema::allocator_outlives_bounds_`] 提供）。
pub(crate) fn borrowed_slice_ty_parts_(ty: &Type) -> Option<(&zyn::syn::Lifetime, &Type)> {
    let ty = strip_option_ty_(ty);
    let Type::Reference(reference) = ty else {
        return None;
    };
    let lifetime = reference.lifetime.as_ref()?;
    let Type::Slice(slice) = &*reference.elem else {
        return None;
    };
    Some((lifetime, &slice.elem))
}

/// 把简单路径类型识别成 leaf kind。
fn leaf_kind_(ty: &Type) -> Option<LeafKind> {
    let ident = path_last_ident_(ty)?;
    let kind = match ident.to_string().as_str() {
        "u8" => LeafKind::U8,
        "u16" => LeafKind::U16,
        "u32" => LeafKind::U32,
        "u64" => LeafKind::U64,
        "u128" => LeafKind::U128,
        "i8" => LeafKind::I8,
        "i16" => LeafKind::I16,
        "i32" => LeafKind::I32,
        "i64" => LeafKind::I64,
        "i128" => LeafKind::I128,
        "f32" => LeafKind::F32,
        "f64" => LeafKind::F64,
        "bool" => LeafKind::Bool,
        "char" => LeafKind::Char,
        "String" => LeafKind::String,
        _ => return None,
    };
    Some(kind)
}

/// 字段类型分析结果：外层是否 `Option` + 内层 wire 形态。
struct AnalyzedType {
    optional: bool,
    wire: WireShape,
    /// 容器 allocator 的类型来源：`None` 表示类型没有显式 allocator 实参（用
    /// `Global`），`Param(A)` 表示 `Vec<T, A>` / `String<A>` 等声明参数的
    /// allocator（解码侧经隐藏 provider 取值），`Concrete(ty)` 表示具体 allocator
    /// （解码侧继续用 `<ty as Default>::default()`）。
    allocator: AllocatorKind,
    /// 内层容器的 allocator（P3-5d：嵌套内联序列 `Vec<Vec<T, A>>` /
    /// `BTreeMap<K, Vec<T, A>>` 的内层显式 allocator）。
    ///
    /// 与外层 `allocator` 分开保存：`WireShape` 需要保持 `Copy`，而
    /// [`AllocatorKind::Concrete`] 含 `syn::Type`（非 `Copy`），故放在分析结果上、
    /// 由 [`FieldSchema::inner_allocator`] 透传给生成器。
    pub(crate) inner_allocator: Option<AllocatorKind>,
}

impl AnalyzedType {
    /// 不携带 allocator 的分析结果。
    fn plain_(wire: WireShape) -> Self {
        AnalyzedType {
            optional: false,
            wire,
            allocator: AllocatorKind::None,
            inner_allocator: None,
        }
    }
}

/// 分析字段/元素类型。
fn analyze_type_(ty: &Type, type_params: &[Ident]) -> Result<AnalyzedType> {
    // `PhantomData<...>`：只允许作为 `#[denco(skip)]` 字段（allocator witness），
    // 由 `struct_schema_` 特判为无 wire 的跳过字段；其余位置没有 wire 语义。
    if is_phantom_data_(ty) {
        return Err(Error::new_spanned(
            ty,
            "`PhantomData` 只能作为 `#[denco(skip)]` 字段（用于为只有借用字段的类型声明 allocator 参数 witness）",
        ));
    }
    // `()`（unit）
    if let Type::Tuple(tuple) = ty
        && tuple.elems.is_empty()
    {
        return Ok(AnalyzedType::plain_(WireShape::Leaf(LeafKind::Unit)));
    }
    // 定长数组 `[T; N]`（元素 leaf / 用户类型 / P3-5b 借用 leaf）。
    if let Type::Array(array) = ty {
        let element = analyze_type_(&array.elem, type_params)?;
        if element.optional {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持 Option<...> 作为数组元素",
            ));
        }
        let len = array_len_(&array.len)?;
        // P3-5b：借用 leaf 元素（`&'a str` / `&'a [u8]` / `&'a mut [u8]`）
        // 即时拷贝到 arena，数组本身是定长槽。
        if let Some(elem) = borrowed_leaf_from_wire_(element.wire) {
            return Ok(AnalyzedType::plain_(WireShape::ArrayBorrowedLeaf {
                elem,
                len,
            }));
        }
        if element.wire.is_borrowed_() {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持数组元素位置的借用切片（`&[T]` / `&[Inner]` 作为数组元素留后续阶段；`&'a str` / `&'a [u8]` 已支持）",
            ));
        }
        let wire = match element.wire {
            WireShape::Leaf(kind) => WireShape::ArrayLeaf { kind, len },
            WireShape::UserType => WireShape::ArrayUser { len },
            _ => {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持嵌套容器作为数组元素",
                ));
            }
        };
        return Ok(AnalyzedType::plain_(wire));
    }
    // 借用字段 `&'a str` / `&'a [u8]` / `&'a [T]` / `&'a mut [T]`（P3-3/P3-4）。
    //
    // 只允许**命名生命周期**：arena 借用输出需要把 `A: 'l` 约束与字段声明的
    // 生命周期绑死（匿名/省略生命周期无法在生成物里表达 `Box::leak::<'l>` 与
    // `copy_*_in::<'l>`）。
    if let Type::Reference(reference) = ty {
        if reference.lifetime.is_none() {
            return Err(Error::new_spanned(
                ty,
                "denco derive 的借用字段必须写命名生命周期（如 `&'a str` / `&'a [T]` / `&'a mut [T]`）",
            ));
        }
        let mutable = reference.mutability.is_some();
        if let Type::Slice(slice) = &*reference.elem {
            if is_u8_(&slice.elem) {
                return Ok(AnalyzedType::plain_(WireShape::BorrowedBytes { mutable }));
            }
            let element = analyze_type_(&slice.elem, type_params)?;
            if element.optional {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 Option<...> 作为借用切片元素",
                ));
            }
            let wire = match element.wire {
                WireShape::Leaf(kind) => WireShape::BorrowedSliceLeaf { kind, mutable },
                // 用户类型元素切片：编码与解码都支持（解码 P3-5a 起复用
                // `Vec<Inner, A>` 子机 + `Box::leak`）。
                WireShape::UserType => WireShape::SliceUser { mutable },
                _ => {
                    return Err(Error::new_spanned(
                        ty,
                        "denco derive 暂不支持嵌套容器作为借用切片元素",
                    ));
                }
            };
            return Ok(AnalyzedType::plain_(wire));
        }
        if path_last_ident_(&reference.elem).is_some_and(|ident| ident == "str") {
            if mutable {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 `&mut str`（只支持 `&'a str` / `&'a [T]` / `&'a mut [T]`）",
                ));
            }
            return Ok(AnalyzedType::plain_(WireShape::BorrowedStr));
        }
        return Err(Error::new_spanned(
            ty,
            "denco derive 的引用字段只支持 `&'a str` / `&'a [u8]` / `&'a [T]` / `&'a mut [T]`",
        ));
    }
    let Some(ident) = path_last_ident_(ty) else {
        return Err(Error::new_spanned(
            ty,
            "denco derive 不支持该类型；支持标量、String、Vec<leaf>、Vec<Option<leaf>>、Option<leaf> 与已派生用户类型",
        ));
    };
    let args = path_type_args_types_(ty)
        .ok_or_else(|| Error::new_spanned(ty, "denco derive 暂不支持带非类型泛型实参的类型"))?;
    // Option<T>：外层 optional；allocator 信息从内层继承。
    if ident == "Option" {
        let [inner] = args.as_slice() else {
            return Err(Error::new_spanned(ty, "Option 必须恰好有一个类型实参"));
        };
        let inner_analyzed = analyze_type_(inner, type_params)?;
        if inner_analyzed.optional {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持 Option<Option<T>>（三态表示仍待定）",
            ));
        }
        return Ok(AnalyzedType {
            optional: true,
            wire: inner_analyzed.wire,
            allocator: inner_analyzed.allocator,
            // P3-5d：`Option<Vec<Vec<T, A>>>` 的内层 allocator 随内层分析结果透传。
            inner_allocator: inner_analyzed.inner_allocator.clone(),
        });
    }
    // 序列 / 集合容器：`Vec<T> / VecDeque<T> / LinkedList<T> / BinaryHeap<T> /
    // BTreeSet<T>`（可选 allocator 实参；集合暂不支持 allocator 参数）。
    let container = match ident.to_string().as_str() {
        "Vec" => Some(SeqContainerKind::Vec),
        "VecDeque" => Some(SeqContainerKind::VecDeque),
        "LinkedList" => Some(SeqContainerKind::LinkedList),
        "BinaryHeap" => Some(SeqContainerKind::BinaryHeap),
        "BTreeSet" => Some(SeqContainerKind::BTreeSet),
        "HashSet" => Some(SeqContainerKind::HashSet),
        _ => None,
    };
    if let Some(container) = container {
        let Some(first) = args.first() else {
            return Err(Error::new_spanned(ty, "序列容器必须至少有一个元素类型实参"));
        };
        if args.len() > 2usize {
            return Err(Error::new_spanned(
                ty,
                "denco derive 的序列容器最多支持一个元素类型与一个 allocator 实参",
            ));
        }
        // 集合的第二个实参是 hasher（`HashSet<T, S>`），没有 allocator 投影。
        let allocator = args
            .get(1usize)
            .map(|allocator| classify_allocator_(allocator, type_params))
            .unwrap_or(AllocatorKind::None);
        if container.is_set_() && container != SeqContainerKind::HashSet && !allocator.is_none_() {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持 allocator 泛型的 BTreeSet（P3；默认 allocator 集合可用）",
            ));
        }
        // 只有 `Vec<u8>` 映射 Bytes（与既有约定一致）；其余容器 u8 仍是元素序列。
        if container == SeqContainerKind::Vec && is_u8_(first) {
            return Ok(AnalyzedType {
                optional: false,
                wire: WireShape::Leaf(LeafKind::Bytes),
                allocator,
                inner_allocator: None,
            });
        }
        let element = analyze_type_(first, type_params)?;
        if container.is_set_() && element.optional {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持 Option<...> 作为集合元素",
            ));
        }
        // P3-5b：容器元素是借用 leaf（`Vec<&'a str>` / `Vec<Option<&'a str>>` /
        // `Vec<&'a [u8]>`）。wire 与 `Vec<String>` / `Vec<Vec<u8>>` 一致，元素在
        // 解码时用 arena 拷贝；容器 allocator 与 arena allocator 相互独立。
        if let Some(elem) = borrowed_leaf_from_wire_(element.wire) {
            return Ok(AnalyzedType {
                optional: false,
                wire: WireShape::VecBorrowedLeaf {
                    container,
                    elem,
                    elem_optional: element.optional,
                },
                allocator,
                inner_allocator: None,
            });
        }
        if element.wire.is_borrowed_() {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持容器元素位置的借用切片（`&[T]` / `&[Inner]` 作为容器元素留后续阶段；`&'a str` / `&'a [u8]` 已支持）",
            ));
        }
        // 嵌套容器：外层序列的元素是一层内联 `Vec<T>`（`Vec<Vec<T>>` /
        // `Vec<Option<Vec<T>>>`）。内层只允许 `Vec<T>`，T 为 leaf 或已派生用户
        // 类型；内层再嵌套、内层 Option 元素、内层显式 allocator 都拒绝。
        match element.wire {
            WireShape::VecLeaf {
                container: inner_container,
                kind,
                elem_optional: inner_elem_optional,
            } => {
                if inner_container.is_set_() && inner_elem_optional {
                    return Err(Error::new_spanned(
                        ty,
                        "denco derive 暂不支持集合作为内层容器时元素再为 Option<...>",
                    ));
                }
                return Ok(AnalyzedType {
                    optional: false,
                    wire: WireShape::NestedSeq {
                        container,
                        elem_optional: element.optional,
                        inner_container,
                        inner_elem_optional,
                        inner: NestedInnerElem::Leaf(kind),
                    },
                    allocator,
                    inner_allocator: Some(element.allocator.clone()),
                });
            }
            WireShape::VecUser {
                container: inner_container,
                elem_optional: inner_elem_optional,
            } => {
                if inner_container.is_set_() && inner_elem_optional {
                    return Err(Error::new_spanned(
                        ty,
                        "denco derive 暂不支持集合作为内层容器时元素再为 Option<...>",
                    ));
                }
                return Ok(AnalyzedType {
                    optional: false,
                    wire: WireShape::NestedSeq {
                        container,
                        elem_optional: element.optional,
                        inner_container,
                        inner_elem_optional,
                        inner: NestedInnerElem::User,
                    },
                    allocator,
                    inner_allocator: Some(element.allocator.clone()),
                });
            }
            _ => {}
        }
        // 序列元素是自由 map：`Vec<BTreeMap<K, V>>` /
        // `Vec<Option<BTreeMap<K, V>>>`。外层只允许顺序容器；map 的
        // allocator 与更深的 value 容器留后续阶段。
        let map_element = match element.wire {
            WireShape::MapLeaf {
                container: map,
                key,
                value,
            } => Some((map, key, MapElemValue::Leaf(value))),
            WireShape::MapUser {
                container: map,
                key,
            } => Some((map, key, MapElemValue::User)),
            _ => None,
        };
        if let Some((map, key, value)) = map_element {
            if matches!(
                container,
                SeqContainerKind::BinaryHeap
                    | SeqContainerKind::BTreeSet
                    | SeqContainerKind::HashSet
            ) {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 map 作为集合/堆元素（可用 Vec / VecDeque / LinkedList）",
                ));
            }
            if !element.allocator.is_none_() {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 map 元素的显式 allocator（如 Vec<BTreeMap<K, V, A>>，属 P3）",
                ));
            }
            return Ok(AnalyzedType {
                optional: false,
                wire: WireShape::VecMap {
                    container,
                    elem_optional: element.optional,
                    map,
                    key,
                    value,
                },
                allocator,
                inner_allocator: None,
            });
        }
        let wire = match (element.optional, element.wire) {
            (true, WireShape::Leaf(kind)) => WireShape::VecLeaf {
                container,
                kind,
                elem_optional: true,
            },
            (false, WireShape::Leaf(kind)) => WireShape::VecLeaf {
                container,
                kind,
                elem_optional: false,
            },
            (elem_optional, WireShape::UserType) => WireShape::VecUser {
                container,
                elem_optional,
            },
            _ => {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 的序列容器元素只支持 leaf、已派生用户类型或一层内联序列（Vec<Vec<T>> / 内层任意序列容器）；三层及以上嵌套（如 Vec<Vec<Vec<T>>>）与数组元素暂不支持",
                ));
            }
        };
        return Ok(AnalyzedType {
            optional: false,
            wire,
            allocator,
            inner_allocator: None,
        });
    }
    // 自由 map 容器 `BTreeMap<K, V>` / `HashMap<K, V, S>`（P2 只支持默认
    // allocator；value 支持 leaf 与已派生用户类型）。
    let map_container = match ident.to_string().as_str() {
        "BTreeMap" => Some(MapContainerKind::BTreeMap),
        "HashMap" => Some(MapContainerKind::HashMap),
        _ => None,
    };
    if let Some(container) = map_container {
        let max_args = if container == MapContainerKind::HashMap {
            3usize
        } else {
            2usize
        };
        if args.len() < 2usize || args.len() > max_args {
            return Err(Error::new_spanned(
                ty,
                "denco derive 的 map 需要 K, V（HashMap 可选 hasher）；allocator 参数属 P3",
            ));
        }
        let key_ty = args[0usize];
        let value_ty = args[1usize];
        let Some(key) = leaf_kind_(key_ty) else {
            return Err(Error::new_spanned(
                key_ty,
                "denco derive 的 map key 只支持 String 与整数标量",
            ));
        };
        if !is_map_key_kind_(key) {
            return Err(Error::new_spanned(
                key_ty,
                "denco derive 的 map key 只支持 String 与整数标量",
            ));
        }
        let value = analyze_type_(value_ty, type_params)?;
        if value.optional {
            return Err(Error::new_spanned(
                value_ty,
                "denco derive 暂不支持 Option<...> 作为 map value",
            ));
        }
        if value.wire.is_borrowed_() {
            return Err(Error::new_spanned(
                value_ty,
                "denco derive 暂不支持 map value 位置的借用类型（map 内借用的后续阶段；struct 字段 / 容器元素 / 数组元素 / 包装内部已支持）",
            ));
        }
        // 嵌套容器：map value 是一层内联 `Vec<T>`（`BTreeMap<K, Vec<T>>`）。
        match value.wire {
            WireShape::VecLeaf {
                container: inner_container,
                kind,
                elem_optional: inner_elem_optional,
            } => {
                if inner_container.is_set_() && inner_elem_optional {
                    return Err(Error::new_spanned(
                        value_ty,
                        "denco derive 暂不支持集合作为 map 内联序列的内层容器时元素再为 Option<...>",
                    ));
                }
                return Ok(AnalyzedType {
                    optional: false,
                    wire: WireShape::MapNestedSeq {
                        container,
                        key,
                        inner_container,
                        inner_elem_optional,
                        inner: NestedInnerElem::Leaf(kind),
                    },
                    allocator: AllocatorKind::None,
                    inner_allocator: Some(value.allocator.clone()),
                });
            }
            WireShape::VecUser {
                container: inner_container,
                elem_optional: inner_elem_optional,
            } => {
                if inner_container.is_set_() && inner_elem_optional {
                    return Err(Error::new_spanned(
                        value_ty,
                        "denco derive 暂不支持集合作为 map 内联序列的内层容器时元素再为 Option<...>",
                    ));
                }
                return Ok(AnalyzedType {
                    optional: false,
                    wire: WireShape::MapNestedSeq {
                        container,
                        key,
                        inner_container,
                        inner_elem_optional,
                        inner: NestedInnerElem::User,
                    },
                    allocator: AllocatorKind::None,
                    inner_allocator: Some(value.allocator.clone()),
                });
            }
            _ => {}
        }
        let wire = match value.wire {
            WireShape::Leaf(value) => WireShape::MapLeaf {
                container,
                key,
                value,
            },
            WireShape::UserType => WireShape::MapUser { container, key },
            _ => {
                return Err(Error::new_spanned(
                    value_ty,
                    "denco derive 的 map value 目前只支持 leaf、已派生用户类型或一层内联序列（内层任意序列容器）；三层及以上嵌套暂不支持",
                ));
            }
        };
        return Ok(AnalyzedType::plain_(wire));
    }
    // owned 切片容器 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>`。
    if matches!(ident.to_string().as_str(), "Box" | "Rc" | "Arc") {
        let container = match ident.to_string().as_str() {
            "Box" => OwnedSliceContainer::Box,
            "Rc" => OwnedSliceContainer::Rc,
            _ => OwnedSliceContainer::Arc,
        };
        let Some(first) = args.first() else {
            return Err(Error::new_spanned(ty, "Box/Rc/Arc 必须至少有一个类型实参"));
        };
        let allocator = args
            .get(1usize)
            .map(|allocator| classify_allocator_(allocator, type_params))
            .unwrap_or(AllocatorKind::None);
        let wrapper = match container {
            OwnedSliceContainer::Box => WrapperKind::Box,
            OwnedSliceContainer::Rc => WrapperKind::Rc,
            OwnedSliceContainer::Arc => WrapperKind::Arc,
        };
        let Type::Slice(slice) = first else {
            if wrapper != WrapperKind::Box && !allocator.is_none_() {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 allocator 泛型的 Rc<T> / Arc<T>（nightly allocator_ext，P3）",
                ));
            }
            let inner = analyze_type_(first, type_params)?;
            if inner.optional {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 Option<...> 作为包装容器元素",
                ));
            }
            // P3-5b：包装内部是借用 leaf（`Box<&'a str>` / `Arc<&'a [u8]>`）。
            // 内部借用值先即时拷贝进 arena，再由包装容器自身的 allocator 装箱。
            if let Some(elem) = borrowed_leaf_from_wire_(inner.wire) {
                return Ok(AnalyzedType {
                    optional: false,
                    wire: WireShape::WrappedBorrowedLeaf {
                        container: wrapper,
                        elem,
                    },
                    allocator,
                    inner_allocator: None,
                });
            }
            if inner.wire.is_borrowed_() {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持包装容器内部的借用切片（`Box<&[T]>` 等留后续阶段；`Box<&'a str>` / `Arc<&'a [u8]>` 已支持）",
                ));
            }
            let wire = match inner.wire {
                WireShape::Leaf(kind) => WireShape::WrappedLeaf {
                    container: wrapper,
                    kind,
                },
                WireShape::UserType => WireShape::WrappedUser { container: wrapper },
                _ => {
                    return Err(Error::new_spanned(
                        ty,
                        "denco derive 的 Box/Rc/Arc 元素只支持 leaf 或已派生用户类型（切片形式为 owned 切片容器）",
                    ));
                }
            };
            return Ok(AnalyzedType {
                optional: false,
                wire,
                allocator,
                inner_allocator: None,
            });
        };
        let wire = if is_u8_(&slice.elem) {
            WireShape::OwnedSlice {
                container,
                kind: LeafKind::Bytes,
            }
        } else if let Some(kind) = leaf_kind_(&slice.elem) {
            WireShape::OwnedSlice { container, kind }
        } else {
            WireShape::OwnedSliceUser { container }
        };
        return Ok(AnalyzedType {
            optional: false,
            wire,
            allocator,
            inner_allocator: None,
        });
    }
    // 标量 / String（`abs_str::String<A>` 也走 leaf；其 allocator 实参记录成
    // `AllocatorKind`，解码侧改经 provider 构造，不再依赖
    // `String<A>: From<&str>` 隐含的 `A: Default` 约束。
    if let Some(kind) = leaf_kind_(ty) {
        if kind == LeafKind::String {
            let allocator = match args.as_slice() {
                [] => AllocatorKind::None,
                [allocator] => classify_allocator_(allocator, type_params),
                _ => {
                    return Err(Error::new_spanned(
                        ty,
                        "denco derive 的 String 最多支持一个 allocator 泛型实参",
                    ));
                }
            };
            return Ok(AnalyzedType {
                optional: false,
                wire: WireShape::Leaf(kind),
                allocator,
                inner_allocator: None,
            });
        }
        return Ok(AnalyzedType::plain_(WireShape::Leaf(kind)));
    }
    // 其余视为已派生用户类型。P2 起允许带泛型实参（allocator 泛型用户类型，
    // 如 `Foo<A>`），实参必须是本类型声明的 allocator 类型参数。
    for arg in &args {
        let supported = matches!(
            path_last_ident_(arg),
            Some(arg_ident) if type_params.iter().any(|param| param == arg_ident)
        );
        if !supported {
            return Err(Error::new_spanned(
                ty,
                "denco derive 的泛型用户类型实参必须是本类型声明的 allocator 类型参数",
            ));
        }
    }
    Ok(AnalyzedType::plain_(WireShape::UserType))
}

/// 由扁平类型分析结果构建递归 wire 树（S1 归一化）。
///
/// 这是 S1 的「双路径等价」保险：`analyze_type_` 保持原样（门禁 / 错误消息 /
/// span 全部不变），生成器继续消费它产出的扁平 [`WireShape`]；本函数把同一份
/// 分析结果额外归一化成递归 [`Node`] 存进 schema，供 S2 起逐步切换。
///
/// debug 构建下断言 `project_flat_(node_from_flat_(x)) == x`（allocator 按
/// 结构比较）：若归一化映射丢语义，derive 展开期立即报出内部一致性错误。
fn analyzed_node_(analyzed: &AnalyzedType, position: ElemPosition) -> Node {
    let node = node_from_flat_(
        analyzed.wire,
        analyzed.optional,
        position,
        &analyzed.allocator,
        analyzed.inner_allocator.as_ref(),
    );
    debug_assert_eq!(
        node.site_.position_, position,
        "递归 wire 树节点位置与调用方语义不一致"
    );
    debug_assert!(
        project_flat_(&node).is_some_and(|projected| {
            projected.optional_ == analyzed.optional
                && projected.wire_ == analyzed.wire
                && same_allocator_kind_(&projected.allocator_, &analyzed.allocator)
                && match (&projected.inner_allocator_, &analyzed.inner_allocator) {
                    (None, None) => true,
                    (Some(left), Some(right)) => same_allocator_kind_(left, right),
                    _ => false,
                }
        }),
        "递归 wire 树与扁平 wire 形态不一致（S1 归一化映射 bug）"
    );
    node
}

/// 构造 enum payload 元素 schema（附带递归 wire 树）。
fn payload_element_(ty: Type, analyzed: AnalyzedType, position: ElemPosition) -> PayloadElement {
    let node = analyzed_node_(&analyzed, position);
    PayloadElement {
        ty,
        wire: analyzed.wire,
        allocator: analyzed.allocator,
        node,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// struct / enum 解析
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 解析具名字段列表为 `StructSchema`。
///
/// `position` 是该字段集合在父结构里的位置（顶层 struct 字段传
/// [`ElemPosition::Field`]，enum struct variant 字段传
/// [`ElemPosition::EnumStructField`]），只影响递归 wire 树的位置语义。
fn struct_schema_(
    fields: &Fields,
    width: SchemaTagWidth,
    owner: &Ident,
    type_params: &[Ident],
    position: ElemPosition,
) -> Result<StructSchema> {
    let Fields::Named(named) = fields else {
        return Err(Error::new_spanned(
            owner,
            "denco derive 目前只支持具名字段 struct；tuple struct 暂不支持",
        ));
    };
    let mut parsed: Vec<(Field, FieldAttrs, AnalyzedType)> = Vec::new();
    for field in &named.named {
        let attrs = field_attrs_(&field.attrs)?;
        // `#[denco(skip)]` 的 `PhantomData<A>` 是「allocator 参数 witness」：
        // 它没有 wire 语义，只用于让只有借用字段的类型在声明处使用 allocator
        // 参数；按无 wire 的跳过字段处理（存在性/编解码都跳过）。
        let analyzed = if attrs.skip && is_phantom_data_(&field.ty) {
            AnalyzedType::plain_(WireShape::Leaf(LeafKind::Unit))
        } else {
            analyze_type_(&field.ty, type_params)?
        };
        parsed.push((field.clone(), attrs, analyzed));
    }
    let names: Vec<String> = parsed
        .iter()
        .map(|(field, attrs, _)| {
            let ident = field.ident.as_ref().expect("具名字段必有 ident");
            attrs
                .rename
                .clone()
                .unwrap_or_else(|| canonical_name_(ident))
        })
        .collect();
    let explicit: Vec<Option<u32>> = parsed
        .iter()
        .map(|(_, attrs, _)| if attrs.skip { None } else { attrs.tag })
        .collect();
    // skip 字段不参与 tag 分配与碰撞检测。
    let mut tag_names: Vec<String> = Vec::new();
    let mut tag_explicit: Vec<Option<u32>> = Vec::new();
    let mut tag_index_to_field: Vec<usize> = Vec::new();
    for (index, (_, attrs, _)) in parsed.iter().enumerate() {
        if attrs.skip {
            continue;
        }
        tag_names.push(names[index].clone());
        tag_explicit.push(explicit[index]);
        tag_index_to_field.push(index);
    }
    let resolved = resolve_tags_(width, &tag_names, &tag_explicit)?;
    let mut tags: Vec<u32> = vec![0u32; parsed.len()];
    for (slot, index) in tag_index_to_field.iter().enumerate() {
        tags[*index] = resolved[slot];
    }
    let mut fields = Vec::with_capacity(parsed.len());
    for (index, (field, attrs, analyzed)) in parsed.into_iter().enumerate() {
        let ident = field.ident.clone().expect("具名字段必有 ident");
        let presence = if attrs.skip {
            Presence::Skipped
        } else if attrs.default {
            Presence::Default
        } else if analyzed.optional {
            Presence::Optional
        } else {
            Presence::Required
        };
        let node = analyzed_node_(&analyzed, position);
        fields.push(FieldSchema {
            ident,
            ty: field.ty.clone(),
            name: names[index].clone(),
            aliases: attrs.aliases,
            tag: tags[index],
            presence,
            wire: analyzed.wire,
            allocator: analyzed.allocator,
            inner_allocator: analyzed.inner_allocator,
            node,
            index,
        });
    }
    Ok(StructSchema { fields })
}

/// 解析 enum variant 列表为 `EnumSchema`。
fn enum_schema_(
    variants: &zyn::syn::punctuated::Punctuated<zyn::syn::Variant, zyn::syn::Token![,]>,
    width: SchemaTagWidth,
    owner: &Ident,
    type_params: &[Ident],
) -> Result<EnumSchema> {
    let mut parsed = Vec::new();
    for variant in variants {
        let attrs = field_attrs_(&variant.attrs)?;
        let shape = match &variant.fields {
            Fields::Unit => VariantShape::Unit,
            Fields::Unnamed(unnamed) => {
                let mut analyzed_elements: Vec<(Type, AnalyzedType)> = Vec::new();
                for field in &unnamed.unnamed {
                    let analyzed = analyze_type_(&field.ty, type_params)?;
                    if analyzed.optional {
                        return Err(Error::new_spanned(
                            &field.ty,
                            "denco derive 暂不支持 Option<...> 作为 enum payload 元素",
                        ));
                    }
                    // P3-5c/c2：newtype/tuple payload 元素放开「借用 leaf」
                    // （`&'a str` / `&'a [u8]`）与「借用切片（leaf 元素）」
                    // （`N(&'a [u32])`）；用户类型元素借用切片（`&'a [Inner]`）
                    // 与借用容器仍留后续阶段。
                    if analyzed.wire.is_borrowed_()
                        && borrowed_leaf_from_wire_(analyzed.wire).is_none()
                        && !matches!(
                            analyzed.wire,
                            WireShape::BorrowedSliceLeaf { .. } | WireShape::SliceUser { .. }
                        )
                    {
                        return Err(Error::new_spanned(
                            &field.ty,
                            "denco derive 暂不支持 enum payload 的借用容器（`Vec<&'a str>` 等 payload 留后续阶段；`&'a str` / `&'a [T]` payload 已支持）",
                        ));
                    }
                    analyzed_elements.push((field.ty.clone(), analyzed));
                }
                match analyzed_elements.len() {
                    0usize => {
                        return Err(Error::new_spanned(
                            variant,
                            "denco derive 不支持零字段 tuple variant",
                        ));
                    }
                    1usize => {
                        let (ty, analyzed) = analyzed_elements.remove(0usize);
                        VariantShape::Newtype(payload_element_(
                            ty,
                            analyzed,
                            ElemPosition::EnumNewtypePayload,
                        ))
                    }
                    _ => VariantShape::Tuple(
                        analyzed_elements
                            .into_iter()
                            .map(|(ty, analyzed)| {
                                payload_element_(ty, analyzed, ElemPosition::EnumTupleElem)
                            })
                            .collect(),
                    ),
                }
            }
            Fields::Named(named) => {
                let schema = struct_schema_(
                    &Fields::Named(named.clone()),
                    width,
                    owner,
                    type_params,
                    ElemPosition::EnumStructField,
                )?;
                // P3-5c/c2：struct variant 字段放开「借用 leaf」与「借用切片
                // （leaf / 用户类型元素）」（`V { nums: &'a [u32] }`、
                // `Option<&'a [u32]>`、`V { items: &'a [Inner] }`）；借用容器
                // （`Vec<&'a str>` 等）仍留后续阶段。
                for field in &schema.fields {
                    if field.presence != Presence::Skipped
                        && field.wire.is_borrowed_()
                        && borrowed_leaf_from_wire_(field.wire).is_none()
                        && !matches!(
                            field.wire,
                            WireShape::BorrowedSliceLeaf { .. } | WireShape::SliceUser { .. }
                        )
                    {
                        return Err(Error::new_spanned(
                            &field.ty,
                            "denco derive 暂不支持 enum struct variant 字段的借用容器（`Vec<&'a str>` 等字段留后续阶段；`&'a str` / `&'a [T]` 已支持）",
                        ));
                    }
                }
                VariantShape::Struct(schema)
            }
        };
        if attrs.default || attrs.skip {
            return Err(Error::new_spanned(
                variant,
                "denco derive 的 #[denco(default)] / #[denco(skip)] 只适用于 struct 字段",
            ));
        }
        let name = attrs
            .rename
            .clone()
            .unwrap_or_else(|| canonical_name_(&variant.ident));
        parsed.push((variant, attrs, name, shape));
    }
    let names: Vec<String> = parsed.iter().map(|(_, _, name, _)| name.clone()).collect();
    let explicit: Vec<Option<u32>> = parsed.iter().map(|(_, attrs, _, _)| attrs.tag).collect();
    let resolved = resolve_tags_(width, &names, &explicit)?;
    let mut variants = Vec::with_capacity(parsed.len());
    for (index, (variant, _attrs, name, shape)) in parsed.into_iter().enumerate() {
        variants.push(VariantSchema {
            ident: variant.ident.clone(),
            name,
            aliases: _attrs.aliases,
            tag: resolved[index],
            shape,
        });
    }
    Ok(EnumSchema { variants })
}

/// 判断一个泛型类型参数的约束里是否出现 `Allocator`。
///
/// P2 只接受 allocator 类类型参数（`A: Allocator`）；约束可以写成
/// `Allocator` 或 `core::alloc::Allocator`（按路径最后一段识别）。
fn has_allocator_bound_(param: &zyn::syn::TypeParam) -> bool {
    param.bounds.iter().any(|bound| {
        let zyn::syn::TypeParamBound::Trait(bound) = bound else {
            return false;
        };
        matches!(
            bound.path.segments.last(),
            Some(segment) if segment.ident == "Allocator"
        )
    })
}

/// 解析 `derive` 输入。
pub(crate) fn parse_schema_(input: &DeriveInput) -> Result<TypeSchema> {
    if input.generics.where_clause.is_some() {
        return Err(Error::new_spanned(
            &input.ident,
            "denco derive 暂不支持 where 子句；请把 allocator 约束直接写在泛型参数上（如 `Foo<A: Allocator>`）",
        ));
    }
    let mut generics: Vec<GenericEntry> = Vec::new();
    let mut type_params: Vec<Ident> = Vec::new();
    for param in &input.generics.params {
        match param {
            zyn::syn::GenericParam::Lifetime(lifetime) => {
                generics.push(GenericEntry::Lifetime(lifetime.clone()));
            }
            zyn::syn::GenericParam::Type(type_param) => {
                if !has_allocator_bound_(type_param) {
                    return Err(Error::new_spanned(
                        type_param,
                        "denco derive 的类型泛型参数目前只支持 allocator（需带 `Allocator` 约束）",
                    ));
                }
                type_params.push(type_param.ident.clone());
                generics.push(GenericEntry::Type(type_param.clone()));
            }
            zyn::syn::GenericParam::Const(const_param) => {
                return Err(Error::new_spanned(
                    const_param,
                    "denco derive 暂不支持 const 泛型参数",
                ));
            }
        }
    }
    let attrs = type_attrs_(&input.attrs)?;
    let shape = match &input.data {
        Data::Struct(data) => TypeShape::Struct(struct_schema_(
            &data.fields,
            attrs.tag_width,
            &input.ident,
            &type_params,
            ElemPosition::Field,
        )?),
        Data::Enum(data) => TypeShape::Enum(enum_schema_(
            &data.variants,
            attrs.tag_width,
            &input.ident,
            &type_params,
        )?),
        Data::Union(_) => {
            return Err(Error::new_spanned(
                &input.ident,
                "denco derive 不支持 union",
            ));
        }
    };
    let decoder_name = attrs
        .decoder_name
        .unwrap_or_else(|| Ident::new("denco_decoder", input.ident.span()));
    let encoder_name = attrs
        .encoder_name
        .unwrap_or_else(|| Ident::new("denco_encoder", input.ident.span()));
    Ok(TypeSchema {
        ident: input.ident.clone(),
        generics,
        tag_width: attrs.tag_width,
        decoder_name,
        encoder_name,
        shape,
    })
}

/// 取嵌套用户类型本身（剥掉外层 `Option<...>`）。
///
/// 字段类型是 `Option<Inner>` 时，子机的 `Output` 与构造入口都属于 `Inner`，
/// 而不是 `Option<Inner>`。
pub(crate) fn inner_user_ty_(ty: &Type) -> Type {
    let Type::Path(path) = ty else {
        return ty.clone();
    };
    let Some(segment) = path.path.segments.last() else {
        return ty.clone();
    };
    if segment.ident != "Option" {
        return ty.clone();
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return ty.clone();
    };
    for arg in &args.args {
        if let GenericArgument::Type(inner) = arg {
            return inner.clone();
        }
    }
    ty.clone()
}

/// 取序列容器（`Vec` 族 / 集合）的元素类型（剥掉外层 `Option` 与容器）。
///
/// 用于 `Vec<BTreeMap<K, V>>` 的元素类型（map 类型本身），不参与 wire 判断。
pub(crate) fn sequence_elem_ty_(ty: &Type) -> Type {
    let ty = strip_option_ty_(ty);
    let Type::Path(path) = ty else {
        return ty.clone();
    };
    let Some(segment) = path.path.segments.last() else {
        return ty.clone();
    };
    let supported = matches!(
        segment.ident.to_string().as_str(),
        "Vec" | "VecDeque" | "LinkedList" | "BinaryHeap" | "BTreeSet" | "HashSet"
    );
    if !supported {
        return ty.clone();
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return ty.clone();
    };
    match args.args.first() {
        Some(GenericArgument::Type(inner)) => inner.clone(),
        _ => ty.clone(),
    }
}

/// 取序列容器的元素**声明类型**（剥掉外层 `Option`、容器与元素位置的
/// `Option`）。
///
/// 用于解码生成物在构造序列元素时判断元素自身的 allocator（例如
/// `Vec<abs_str::String<A>, A>` 的元素是 `abs_str::String<A>`）。
pub(crate) fn sequence_elem_decl_ty_(ty: &Type) -> Type {
    strip_option_ty_(&sequence_elem_ty_(ty)).clone()
}

/// 取序列字段的元素用户类型（剥掉外层 `Option<...>` / `Vec<...>`）。
///
/// 适用于 `Vec<Inner>`、`Vec<Option<Inner>>`、`Option<Vec<Inner>>`、
/// `Option<Vec<Option<Inner>>>`；只剥一层 Option 与一层 Vec（顺序无关）。
pub(crate) fn sequence_user_ty_(ty: &Type) -> Type {
    let mut current = ty.clone();
    for _ in 0usize..2usize {
        let Type::Path(path) = &current else {
            break;
        };
        let Some(segment) = path.path.segments.last() else {
            break;
        };
        let is_wrapper = matches!(
            segment.ident.to_string().as_str(),
            "Option" | "Vec" | "VecDeque" | "LinkedList" | "BinaryHeap" | "BTreeSet"
        );
        if !is_wrapper {
            break;
        }
        let PathArguments::AngleBracketed(args) = &segment.arguments else {
            break;
        };
        let Some(GenericArgument::Type(inner)) = args.args.first() else {
            break;
        };
        current = inner.clone();
    }
    current
}

/// 取单值包装容器（`Box<T>` / `Rc<T>` / `Arc<T>`）的元素类型 `T`。
pub(crate) fn wrapper_inner_ty_(ty: &Type) -> Type {
    // 可选字段的 `field.ty` 是 `Option<Box<T>>`，先剥掉外层 `Option`。
    let ty = strip_option_ty_(ty);
    let Type::Path(path) = ty else {
        return ty.clone();
    };
    let Some(segment) = path.path.segments.last() else {
        return ty.clone();
    };
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return ty.clone();
    };
    for arg in &args.args {
        if let GenericArgument::Type(inner) = arg {
            return inner.clone();
        }
    }
    ty.clone()
}

/// 取 `BTreeMap<K, V>` 的 key 类型 `K`。
pub(crate) fn map_key_ty_(ty: &Type) -> Type {
    // 可选字段的 `field.ty` 是 `Option<map>`，先剥掉外层 `Option`。
    let ty = strip_option_ty_(ty);
    let Type::Path(path) = ty else {
        return ty.clone();
    };
    let Some(segment) = path.path.segments.last() else {
        return ty.clone();
    };
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return ty.clone();
    };
    for arg in &args.args {
        if let GenericArgument::Type(inner) = arg {
            return inner.clone();
        }
    }
    ty.clone()
}

/// 取 `BTreeMap<K, V>` 的 value 类型 `V`。
pub(crate) fn map_value_ty_(ty: &Type) -> Type {
    // 可选字段的 `field.ty` 是 `Option<map>`，先剥掉外层 `Option`。
    let ty = strip_option_ty_(ty);
    let Type::Path(path) = ty else {
        return ty.clone();
    };
    let Some(segment) = path.path.segments.last() else {
        return ty.clone();
    };
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return ty.clone();
    };
    let mut types = args.args.iter().filter_map(|arg| match arg {
        GenericArgument::Type(inner) => Some(inner),
        _ => None,
    });
    let _key = types.next();
    types.next().cloned().unwrap_or_else(|| ty.clone())
}

/// 取用户类型序列元素的类型（`Vec<Inner>` / `[Inner; N]` / `Box<[Inner], A>` /
/// `&[Inner]` 都取到 `Inner`）。
pub(crate) fn seq_user_elem_ty_(ty: &Type) -> Type {
    // 可选字段的 `field.ty` 是 `Option<容器>`，先剥掉外层 `Option`。
    let ty = strip_option_ty_(ty);
    match ty {
        Type::Array(array) => (*array.elem).clone(),
        Type::Reference(reference) => match &*reference.elem {
            Type::Slice(slice) => (*slice.elem).clone(),
            _ => ty.clone(),
        },
        Type::Path(path) => {
            let Some(segment) = path.path.segments.last() else {
                return ty.clone();
            };
            if matches!(segment.ident.to_string().as_str(), "Box" | "Rc" | "Arc")
                && let PathArguments::AngleBracketed(args) = &segment.arguments
                && let Some(GenericArgument::Type(Type::Slice(slice))) = args.args.first()
            {
                return (*slice.elem).clone();
            }
            sequence_user_ty_(ty)
        }
        _ => ty.clone(),
    }
}

/// 解析 owned 切片容器的类型参数：返回 `(元素类型, allocator 类型)`。
///
/// `allocator` 在 `Box<[T]>` 这类省略 allocator 实参时返回 `None`（生成物用
/// `Global`）。仅对 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>` 返回 `Some`。
pub(crate) fn owned_slice_parts_(ty: &Type) -> Option<(Type, Option<Type>)> {
    // 可选字段的 `field.ty` 是 `Option<Box<[T]>>`，先剥掉外层 `Option`。
    let ty = strip_option_ty_(ty);
    let Type::Path(path) = ty else {
        return None;
    };
    let segment = path.path.segments.last()?;
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    let mut types = args.args.iter().filter_map(|arg| match arg {
        GenericArgument::Type(ty) => Some(ty),
        _ => None,
    });
    let first = types.next()?;
    let Type::Slice(slice) = first else {
        return None;
    };
    let allocator = types.next().cloned();
    Some(((*slice.elem).clone(), allocator))
}

/// 剥掉类型最外层的 `Option<...>`；不是 `Option` 时原样返回。
///
/// 只用于生成槽类型/容器构造：可选字段的槽是 `Option<字段类型>`，但容器本身
/// （`Box<[T]>` 等）由累积缓冲转换时需要非 `Option` 的容器类型。
pub(crate) fn strip_option_ty_(ty: &Type) -> &Type {
    let Type::Path(path) = ty else {
        return ty;
    };
    let Some(segment) = path.path.segments.last() else {
        return ty;
    };
    if segment.ident != "Option" {
        return ty;
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return ty;
    };
    for arg in &args.args {
        if let GenericArgument::Type(inner) = arg {
            return inner;
        }
    }
    ty
}

/// 取嵌套内联序列（`Vec<Vec<T>>` / `Vec<Option<Vec<T>>>` 等）的内层元素类型
/// `T`。
///
/// 剥掉外层容器、外层元素的 `Option` 与内层容器（任意受支持的序列容器）三层
/// 包装（按需）；剥不动时返回当前类型。只用于生成内层累积容器 `C<T>` 的元素
/// 类型，不参与 wire 判断。
pub(crate) fn nested_seq_inner_elem_ty_(ty: &Type) -> Type {
    let mut current = ty.clone();
    for _ in 0usize..3usize {
        let Type::Path(path) = &current else {
            break;
        };
        let Some(segment) = path.path.segments.last() else {
            break;
        };
        if !matches!(
            segment.ident.to_string().as_str(),
            "Option" | "Vec" | "VecDeque" | "LinkedList" | "BinaryHeap" | "BTreeSet" | "HashSet"
        ) {
            break;
        }
        let PathArguments::AngleBracketed(args) = &segment.arguments else {
            break;
        };
        let Some(GenericArgument::Type(inner)) = args.args.first() else {
            break;
        };
        current = inner.clone();
    }
    current
}

/// 取 map 内联序列（`BTreeMap<K, Vec<T>>` / 内层任意序列容器）的内层元素
/// 类型 `T`。
///
/// 先取 map 的 value 类型，再取其序列容器的第一个类型实参。
pub(crate) fn map_nested_inner_elem_ty_(ty: &Type) -> Type {
    let value_ty = map_value_ty_(ty);
    let elem_ty = path_type_args_(&value_ty)
        .and_then(|args| args.first().map(|elem| (*elem).clone()))
        .unwrap_or(value_ty);
    // 内层元素可能是 `Option<T>`：统一返回不含 Option 的 `T`（元素位 Option
    // 由 `inner_elem_optional` 单独表达）。
    strip_option_ty_(&elem_ty).clone()
}
