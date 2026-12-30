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

use crate::wire_::{
    BorrowPlan, ElemPosition, ElemSite, Node, Wire, container_wire_, leaf_wire_, map_key_node_,
    owned_elem_,
};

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
    ///
    /// 只有带 `Allocator` 约束的类型参数才是 allocator 参数；普通类型参数与 const
    /// 参数不参与 allocator 归类（它们不能出现在 wire 位置，见
    /// [`analyze_node_`] 的泛型检查）。
    pub(crate) fn new_(schema: &TypeSchema) -> Self {
        let type_params = schema
            .generics
            .iter()
            .filter_map(|entry| match entry {
                GenericEntry::Type {
                    param,
                    allocator: true,
                } => Some(param.ident.clone()),
                _ => None,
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

    /// 该 leaf 在 `TokenKindMask` 中的 bit（与 `TokenKind` 声明顺序一致）。
    pub(crate) fn mask_bit_(self) -> u32 {
        match self {
            LeafKind::U8 => 1u32 << 0,
            LeafKind::U16 => 1u32 << 1,
            LeafKind::U32 => 1u32 << 2,
            LeafKind::U64 => 1u32 << 3,
            LeafKind::U128 => 1u32 << 4,
            LeafKind::I8 => 1u32 << 5,
            LeafKind::I16 => 1u32 << 6,
            LeafKind::I32 => 1u32 << 7,
            LeafKind::I64 => 1u32 << 8,
            LeafKind::I128 => 1u32 << 9,
            LeafKind::F32 => 1u32 << 10,
            LeafKind::F64 => 1u32 << 11,
            LeafKind::Bool => 1u32 << 12,
            LeafKind::Char => 1u32 << 13,
            LeafKind::Unit => 1u32 << 14,
            LeafKind::String => 1u32 << 15,
            LeafKind::Bytes => 1u32 << 16,
        }
    }

    /// 生成 `TokenKindMask` 的具名常量表达式（`TokenKindMask::U16` 等）。
    pub(crate) fn mask_token(self) -> TokenStream2 {
        match self {
            LeafKind::U8 => quote!(::abs_denco::message::TokenKindMask::U8),
            LeafKind::U16 => quote!(::abs_denco::message::TokenKindMask::U16),
            LeafKind::U32 => quote!(::abs_denco::message::TokenKindMask::U32),
            LeafKind::U64 => quote!(::abs_denco::message::TokenKindMask::U64),
            LeafKind::U128 => quote!(::abs_denco::message::TokenKindMask::U128),
            LeafKind::I8 => quote!(::abs_denco::message::TokenKindMask::I8),
            LeafKind::I16 => quote!(::abs_denco::message::TokenKindMask::I16),
            LeafKind::I32 => quote!(::abs_denco::message::TokenKindMask::I32),
            LeafKind::I64 => quote!(::abs_denco::message::TokenKindMask::I64),
            LeafKind::I128 => quote!(::abs_denco::message::TokenKindMask::I128),
            LeafKind::F32 => quote!(::abs_denco::message::TokenKindMask::F32),
            LeafKind::F64 => quote!(::abs_denco::message::TokenKindMask::F64),
            LeafKind::Bool => quote!(::abs_denco::message::TokenKindMask::BOOL),
            LeafKind::Char => quote!(::abs_denco::message::TokenKindMask::CHAR),
            LeafKind::Unit => quote!(::abs_denco::message::TokenKindMask::UNIT),
            LeafKind::String => quote!(::abs_denco::message::TokenKindMask::STRING),
            LeafKind::Bytes => quote!(::abs_denco::message::TokenKindMask::BYTES),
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

    /// 生成 `EncodeValue` 对应载荷变体的值表达式前缀（需要载荷表达式作参数）。
    ///
    /// 编码动作里的值统一走 [`EncodeValue`](::abs_denco::message::EncodeValue)；
    /// 与 [`LeafKind::value_variant`] 的区别只在于枚举类型名，解码事件仍用
    /// `ValueRef`。
    pub(crate) fn encode_value_variant_(self) -> TokenStream2 {
        match self {
            LeafKind::U8 => quote!(::abs_denco::message::EncodeValue::U8),
            LeafKind::U16 => quote!(::abs_denco::message::EncodeValue::U16),
            LeafKind::U32 => quote!(::abs_denco::message::EncodeValue::U32),
            LeafKind::U64 => quote!(::abs_denco::message::EncodeValue::U64),
            LeafKind::U128 => quote!(::abs_denco::message::EncodeValue::U128),
            LeafKind::I8 => quote!(::abs_denco::message::EncodeValue::I8),
            LeafKind::I16 => quote!(::abs_denco::message::EncodeValue::I16),
            LeafKind::I32 => quote!(::abs_denco::message::EncodeValue::I32),
            LeafKind::I64 => quote!(::abs_denco::message::EncodeValue::I64),
            LeafKind::I128 => quote!(::abs_denco::message::EncodeValue::I128),
            LeafKind::F32 => quote!(::abs_denco::message::EncodeValue::F32),
            LeafKind::F64 => quote!(::abs_denco::message::EncodeValue::F64),
            LeafKind::Bool => quote!(::abs_denco::message::EncodeValue::Bool),
            LeafKind::Char => quote!(::abs_denco::message::EncodeValue::Char),
            LeafKind::String => quote!(::abs_denco::message::EncodeValue::String),
            LeafKind::Bytes => quote!(::abs_denco::message::EncodeValue::Bytes),
            LeafKind::Unit => quote!(::abs_denco::message::EncodeValue::Null),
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
    /// `BTreeSet<T>` / `BTreeSet<T, A>`。
    BTreeSet,
    /// `HashSet<T>` / `HashSet<T, S>` / `HashSet<T, S, A>`（需要 std；
    /// `S` 用 `Default` 构造）。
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
    /// - `allocator` 为 [`AllocatorKind::None`]：用容器稳定的 `new()` / `default()`；
    /// - `Param` / `Concrete`：用 `new_in`（allocator 值由生成物按 provider /
    ///   `<Ty as Default>::default()` 构造）；
    /// - `HashSet<T, S, A>`：用 `with_hasher(S::default())` 或
    ///   `with_hasher_in(S::default(), alloc)`。
    ///
    /// 该表达式生成在 parser 的 `on_event` 内部（`self` 在作用域内）。
    pub(crate) fn new_expr_(
        &self,
        allocator: &AllocatorKind,
        hasher: Option<&Type>,
    ) -> TokenStream2 {
        let path = self.path_tokens_();
        if *self == SeqContainerKind::HashSet {
            return match (hasher, allocator) {
                (None, AllocatorKind::None) => quote! { #path::default() },
                (Some(hasher), AllocatorKind::None) => quote! {
                    #path::with_hasher(<#hasher as ::core::default::Default>::default())
                },
                (Some(hasher), kind) => {
                    let alloc = kind.alloc_value_self_();
                    quote! {
                        #path::with_hasher_in(
                            <#hasher as ::core::default::Default>::default(),
                            #alloc,
                        )
                    }
                }
                (None, kind) => {
                    let alloc = kind.alloc_value_self_();
                    quote! { #path::new_in(#alloc) }
                }
            };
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
    /// `BTreeMap<K, V>` / `BTreeMap<K, V, A>`（显式 allocator 走
    /// `new_in`；nightly `allocator_ext` / `btreemap_alloc`）。
    BTreeMap,
    /// `HashMap<K, V>` / `HashMap<K, V, S>` / `HashMap<K, V, S, A>`（需要
    /// std；`S` 用 `Default` 构造）。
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
    ///
    /// `allocator` 为 [`AllocatorKind::None`] 时用默认 allocator 的 `new()`；
    /// `Param` / `Concrete` 时用 `new_in`（allocator 值由生成物按 provider /
    /// `<Ty as Default>::default()` 构造）。BTreeMap 的 allocator-aware
    /// `new_in` 要求 `A: AllocatorClone`，由生成物补约束。
    pub(crate) fn new_expr_(
        self,
        allocator: &AllocatorKind,
        hasher: Option<&Type>,
    ) -> TokenStream2 {
        let path = self.path_tokens_();
        match self {
            MapContainerKind::BTreeMap => match allocator {
                AllocatorKind::None => quote! { #path::new() },
                kind => {
                    let alloc = kind.alloc_value_self_();
                    quote! { #path::new_in(#alloc) }
                }
            },
            MapContainerKind::HashMap => match (hasher, allocator) {
                (None, AllocatorKind::None) => quote! { #path::default() },
                (Some(hasher), AllocatorKind::None) => quote! {
                    #path::with_hasher(<#hasher as ::core::default::Default>::default())
                },
                (Some(hasher), kind) => {
                    let alloc = kind.alloc_value_self_();
                    quote! {
                        #path::with_hasher_in(
                            <#hasher as ::core::default::Default>::default(),
                            #alloc,
                        )
                    }
                }
                (None, kind) => {
                    let alloc = kind.alloc_value_self_();
                    quote! { #path::new_in(#alloc) }
                }
            },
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

/// 字段 presence。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Presence {
    /// 必须出现（缺失报 `MissingField`）。
    Required,
    /// 字段类型是 `Option<T>`（Absent 时缺省、Null 时可写 null）。
    Optional,
    /// `#[denco(default)]`：可缺省，缺省填 `Default::default()`；编码总是写出。
    Default,
    /// `#[denco(skip)]` 或 `PhantomData<T>` 字段：不在 wire 上出现，
    /// 值为 `Default::default()`。
    Skipped,
}

/// 单个字段的 schema。
pub(crate) struct FieldSchema {
    /// 字段标识符。
    pub ident: Ident,
    /// 元组结构体字段的声明下标；具名字段为 `None`。
    ///
    /// 元组结构体按位置编码为序列，字段访问用 `self.0` / `value.0` 这类索引
    /// （[`FieldSchema::member_tokens_`]）；`ident` 与 `name` 只作为内部占位
    /// （`name` 为 `"0"` / `"1"`，供 type-id 等元数据使用）。
    pub tuple_index_: Option<usize>,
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
    /// 容器 allocator 的类型来源（`Vec<T, A>` / `Vec<u8, A>` / owned 切片容器
    /// 的第二个实参）；见 [`AllocatorKind`]。
    ///
    /// 与 `node.site_.alloc_` 同源（分析期写入），保留字段以让生成器直接读取。
    pub allocator: AllocatorKind,
    /// 递归 wire 树（S3 起是 schema 的唯一表示）。
    ///
    /// 生成器（`decode_` / `encode_` / 子机模块）统一从该树读取位置、
    /// allocator 与借用语义；扁平形态已删除。
    pub node: Node,
    /// 字段在声明顺序中的下标。
    pub index: usize,
    /// 字段级适配器属性（`as` / `encode_as` / `decode_as`）。
    pub adapter_: AdapterAttrs,
}

impl FieldSchema {
    /// 访问字段成员的 tokens：具名字段为标识符，元组结构体字段为下标字面量。
    ///
    /// 编码生成物拼在 `__value.#member` / `self.#member` 的成员位置使用。
    pub(crate) fn member_tokens_(&self) -> TokenStream2 {
        match self.tuple_index_ {
            Some(index) => {
                let index = zyn::proc_macro2::Literal::usize_unsuffixed(index);
                quote! { #index }
            }
            None => {
                let ident = &self.ident;
                quote! { #ident }
            }
        }
    }
}

/// struct 字段表。
pub(crate) struct StructSchema {
    /// 字段（含 `skip` 字段；生成侧按 presence 过滤）。
    pub fields: Vec<FieldSchema>,
    /// 是否为 tuple struct（`struct Name(T0, T1, ...)`）；wire 上是字段序列。
    pub tuple_: bool,
}

/// enum payload 中的一个元素（newtype 单值 / tuple 元素）。
pub(crate) struct PayloadElement {
    /// 元素 Rust 类型（槽与用户值访问用）。
    pub ty: Type,
    /// 容器 allocator 的类型来源（同 [`FieldSchema::allocator`]）。
    pub allocator: AllocatorKind,
    /// 递归 wire 树（S3 起是 schema 的唯一表示）。
    pub node: Node,
    /// payload 元素级适配器属性（`as` / `encode_as` / `decode_as`）。
    pub adapter_: AdapterAttrs,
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

/// untagged enum 的 payload（newtype variant 的单个叶子值）。
pub(crate) struct UntaggedPayload {
    /// payload 的语义种类。
    pub kind: LeafKind,
    /// payload 的 Rust 类型（构造 / 解构用）。
    pub ty: Type,
    /// 容器 allocator 的类型来源（`String<A>` / `Vec<u8, A>`）。
    pub allocator: AllocatorKind,
}

/// untagged enum 的 variant：unit 或 single newtype。
pub(crate) struct UntaggedVariant {
    /// variant 标识符。
    pub ident: Ident,
    /// newtype payload；unit variant 为 `None`。
    pub payload: Option<UntaggedPayload>,
}

/// 自动判定的 untagged enum 表示。
///
/// 只有「variant 全部是 unit / 单个叶子 payload」且 kind 集合可被 token 层唯一
/// 收敛时才构造；否则 enum 退回 tagged 表示（或 `#[denco(untagged)]` 时报错）。
pub(crate) struct UntaggedSchema {
    /// variant 列表（声明顺序）。
    pub variants: Vec<UntaggedVariant>,
}

/// 类型级 untagged 模式（`#[denco(tagged)]` / `#[denco(untagged)]`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UntaggedMode {
    /// 默认：eligible 时自动 untagged，否则 tagged。
    Auto,
    /// 强制 tagged（`#[denco(tagged)]`）。
    Tagged,
    /// 强制 untagged；不可行时报编译错误。
    Untagged,
}

/// 用户类型的一个泛型参数（按声明顺序保存）。
///
/// A（#17）起解析层接受全部泛型参数形态：生命周期、类型（allocator 或普通
/// 类型参数）与 const 参数。普通类型参数作为**必填直接字段 / payload** 时由
/// [`Wire::Delegate`] 表示（方案 B：委托子机）；其它位置（`Option` / 容器 /
/// 泛型实参）仍由 [`analyze_node_`] 报错。const 参数不能参与 wire。
///
/// 该枚举只在宏展开期短暂存在，变体大小差异没有运行时意义，因此允许
/// `large_enum_variant`。
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub(crate) enum GenericEntry {
    /// 生命周期参数（借用/切片编码使用）。
    Lifetime(zyn::syn::LifetimeParam),
    /// 类型参数；`allocator` 表示它是否是 allocator 类参数（带 `Allocator`
    /// 约束，约束可以写声明位置或 `where` 子句）。
    Type {
        /// 原始类型参数（保留声明约束与默认值）。
        param: zyn::syn::TypeParam,
        /// 是否为 allocator 类类型参数。
        allocator: bool,
    },
    /// const 泛型参数（`const N: usize`）。
    Const(zyn::syn::ConstParam),
}

impl GenericEntry {
    /// 该参数在 `impl<...>` 声明位置的 tokens。
    ///
    /// allocator 类型参数补框架需要的 `Allocator` 约束（P3 起 `Default` 不再
    /// 出现在 parser/入口的 impl 泛型上，而是下放到旧入口方法的 `where`，见
    /// [`TypeSchema::allocator_default_bounds_`]）；普通类型参数只转发用户声明
    /// 的约束；const 参数去掉默认值（默认值不能出现在 impl 泛型上）。
    pub(crate) fn impl_param_tokens_(&self) -> TokenStream2 {
        match self {
            GenericEntry::Lifetime(lifetime) => quote! { #lifetime },
            GenericEntry::Type { param, allocator } => {
                let ident = &param.ident;
                // 用户类型声明上的约束必须原样转发（否则 `Foo<A>` 不满足自身
                // 声明）；allocator 参数再补框架需要的 `Allocator`。
                let declared: Vec<TokenStream2> =
                    param.bounds.iter().map(|bound| quote! { #bound }).collect();
                if *allocator {
                    quote! {
                        #ident: #(#declared +)* ::core::alloc::Allocator
                    }
                } else if declared.is_empty() {
                    quote! { #ident }
                } else {
                    quote! { #ident: #(#declared)+* }
                }
            }
            GenericEntry::Const(param) => {
                let ident = &param.ident;
                let ty = &param.ty;
                // const 参数的默认值不能出现在 impl 泛型声明上。
                quote! { const #ident: #ty }
            }
        }
    }

    /// 该参数作为泛型实参（`'a` / `A` / `N`）的 tokens。
    pub(crate) fn arg_tokens_(&self) -> TokenStream2 {
        match self {
            GenericEntry::Lifetime(lifetime) => {
                let lifetime = &lifetime.lifetime;
                quote! { #lifetime }
            }
            GenericEntry::Type { param, .. } => {
                let ident = &param.ident;
                quote! { #ident }
            }
            GenericEntry::Const(param) => {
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
    /// 用户类型的泛型参数（生命周期 / 类型 / const；A 起接受任意形态）。
    pub generics: Vec<GenericEntry>,
    /// 用户类型声明上的 `where` 子句（原样保存，转发到生成物）。
    pub where_clause: Option<zyn::syn::WhereClause>,
    /// 类型级 tag 宽度。
    pub tag_width: SchemaTagWidth,
    /// 解码入口方法名。
    pub decoder_name: Ident,
    /// 编码入口方法名。
    pub encoder_name: Ident,
    /// 类型形态。
    pub shape: TypeShape,
    /// 自动/显式选择的 untagged 表示；`None` 表示 tagged。
    pub untagged: Option<UntaggedSchema>,
    /// 类型级编码适配器（`encode_as` 或 `as`）；`None` 表示走自身 schema。
    pub encode_adapter_: Option<Type>,
    /// 类型级解码适配器（`decode_as` 或 `as`）；`None` 表示走自身 schema。
    pub decode_adapter_: Option<Type>,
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
                        VariantShape::Newtype(element) => element.node.contains_borrow_(),
                        VariantShape::Tuple(elements) => elements
                            .iter()
                            .any(|element| element.node.contains_borrow_()),
                        VariantShape::Struct(struct_schema) => struct_has_borrowed_(struct_schema),
                    })
            }
        }
    }

    /// 本类型声明的 allocator 类型参数的 idents（按声明顺序）。
    ///
    /// A（#17）起类型参数可以是普通参数；只有带 `Allocator` 约束（声明位置或
    /// `where` 子句）的才是 allocator 参数。
    pub(crate) fn allocator_params_(&self) -> Vec<&Ident> {
        self.generics
            .iter()
            .filter_map(|entry| match entry {
                GenericEntry::Type {
                    param,
                    allocator: true,
                } => Some(&param.ident),
                _ => None,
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
                _ => None,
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

    /// 泛型实参（`'a` / `A` / `N`）的 tokens，用于生成物类型与 RPIT `use<...>`。
    pub(crate) fn generic_args_(&self) -> Vec<TokenStream2> {
        self.generics
            .iter()
            .map(|entry| entry.arg_tokens_())
            .collect()
    }

    /// 泛型委托字段 / payload 的声明类型（按出现顺序，允许重复）。
    ///
    /// 这些类型是用户声明的非 allocator 类型参数（`data: B`）；wire 结构在
    /// 派生期不可知，父机通过 `TrEncode` / `TrDecode` 构造子机。
    /// `#[denco(skip)]` / `PhantomData<T>` 字段不参与（不需要子机）。
    pub(crate) fn delegate_types_(&self) -> Vec<Type> {
        let mut out = Vec::new();
        match &self.shape {
            TypeShape::Struct(struct_schema) => {
                for field in &struct_schema.fields {
                    if field.presence != Presence::Skipped && field.node.is_delegate_() {
                        out.push(field.ty.clone());
                    }
                }
            }
            TypeShape::Enum(enum_schema) => {
                for variant in &enum_schema.variants {
                    match &variant.shape {
                        VariantShape::Unit => {}
                        VariantShape::Newtype(element) => {
                            if element.node.is_delegate_() {
                                out.push(element.ty.clone());
                            }
                        }
                        VariantShape::Tuple(elements) => {
                            for element in elements {
                                if element.node.is_delegate_() {
                                    out.push(element.ty.clone());
                                }
                            }
                        }
                        VariantShape::Struct(struct_schema) => {
                            for field in &struct_schema.fields {
                                if field.presence != Presence::Skipped && field.node.is_delegate_()
                                {
                                    out.push(field.ty.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// 字段 / payload 位置是否存在解码方向适配器。
    pub(crate) fn has_decode_adapters_(&self) -> bool {
        match &self.shape {
            TypeShape::Struct(struct_schema) => struct_schema.fields.iter().any(|field| {
                field.presence != Presence::Skipped && field.adapter_.decode_.is_some()
            }),
            TypeShape::Enum(enum_schema) => {
                enum_schema
                    .variants
                    .iter()
                    .any(|variant| match &variant.shape {
                        VariantShape::Unit => false,
                        VariantShape::Newtype(element) => element.adapter_.decode_.is_some(),
                        VariantShape::Tuple(elements) => elements
                            .iter()
                            .any(|element| element.adapter_.decode_.is_some()),
                        VariantShape::Struct(struct_schema) => {
                            struct_schema.fields.iter().any(|field| {
                                field.presence != Presence::Skipped
                                    && field.adapter_.decode_.is_some()
                            })
                        }
                    })
            }
        }
    }

    /// 解码 parser 是否需要持有父上下文（用于适配器子上下文投影、适配器 / 委托
    /// 字段的 `initial_value`）。
    pub(crate) fn needs_parent_ctx_(&self) -> bool {
        self.has_decode_adapters_() || !self.delegate_types_().is_empty()
    }

    /// 父类型解码 allocator 的类型 tokens（`AdapterDecode<Outer, T>` 的
    /// `Outer` 与 `initial_value` 子上下文的 `Alloc`）。
    ///
    /// 与 [`TrDecode::Alloc`](abs_denco::message::TrDecode::Alloc) 一致：
    /// 0 allocator 且无委托 → `Global`；0 allocator 且有委托 →
    /// `<首个委托类型 as TrDecode>::Alloc`；1 allocator → 该 allocator 参数。
    /// ≥2 allocator 的 `TrDecode` 不生成，调用方应先报错。
    pub(crate) fn parent_alloc_tokens_(&self) -> TokenStream2 {
        let allocators = self.allocator_params_();
        match allocators.as_slice() {
            [] => {
                let delegates = self.delegate_types_();
                if let Some(first) = delegates.first() {
                    quote! { <#first as ::abs_denco::message::TrDecode>::Alloc }
                } else {
                    quote! { ::abs_denco::allocator::Global }
                }
            }
            [allocator] => quote! { #allocator },
            _ => quote! { ::abs_denco::allocator::Global },
        }
    }

    /// 0 allocator + 泛型委托的父类型：parser 的父上下文类型是泛型 `__C`，
    /// 需要把 `__C` 加入 parser 泛型参数与实参。
    pub(crate) fn parent_ctx_is_generic_(&self) -> bool {
        self.allocator_params_().is_empty() && !self.delegate_types_().is_empty()
    }

    /// 用户 `where` 子句谓词的 tokens。
    ///
    /// `Self` 保持原义：只在「`Self` 就是用户类型」的生成物上使用（inherent
    /// 入口 impl、`TrDecode` / `TrEncode` / `TrHasTypeId` impl）。
    pub(crate) fn user_where_predicates_(&self) -> Vec<TokenStream2> {
        self.where_clause
            .as_ref()
            .map(|where_clause| {
                where_clause
                    .predicates
                    .iter()
                    .map(|predicate| quote! { #predicate })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// parser / generator 等**内部生成物**使用的 `where` 谓词：把 `Self`
    /// 重写为用户类型（`Foo<...>`）。
    ///
    /// 内部生成物的 `Self` 是生成物本身（如 `__DencoDecodeFoo`），因此不能原样
    /// 转发用户谓词；例如 `struct Foo where Self: Marker` 在 parser 上必须写成
    /// `where Foo: Marker`，否则会要求 parser 实现 `Marker`。
    pub(crate) fn machine_where_predicates_(&self) -> Vec<TokenStream2> {
        let self_ty = self.self_ty_tokens_();
        self.user_where_predicates_()
            .into_iter()
            .map(|predicate| replace_self_tokens_(predicate, &self_ty))
            .collect()
    }
}

/// 把谓词拼成 `where ...`；空列表返回空 tokens。
pub(crate) fn where_tokens_(predicates: &[TokenStream2]) -> TokenStream2 {
    if predicates.is_empty() {
        quote! {}
    } else {
        quote! { where #(#predicates),* }
    }
}

/// 把 token 流中的 `Self` 标识符替换为 `self_ty`（递归进入分组）。
///
/// 用于把用户 `where` 子句转发到「`Self` 不是用户类型」的内部生成物。
/// `<Self as Trait>::Assoc` 这类形式替换后仍是合法的限定路径。
fn replace_self_tokens_(tokens: TokenStream2, self_ty: &TokenStream2) -> TokenStream2 {
    use zyn::proc_macro2::{Group, TokenTree};
    tokens
        .into_iter()
        .flat_map(|tree| match tree {
            TokenTree::Ident(ident) if ident == "Self" => {
                self_ty.clone().into_iter().collect::<Vec<TokenTree>>()
            }
            TokenTree::Group(group) => {
                let stream = replace_self_tokens_(group.stream(), self_ty);
                let mut replaced = Group::new(group.delimiter(), stream);
                replaced.set_span(group.span());
                vec![TokenTree::Group(replaced)]
            }
            other => vec![other],
        })
        .collect()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 属性解析
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 类型级 `#[denco(...)]` 属性。
struct TypeAttrs {
    tag_width: SchemaTagWidth,
    tag_width_explicit: bool,
    decoder_name: Option<Ident>,
    encoder_name: Option<Ident>,
    untagged: UntaggedMode,
    /// `as`（双向）适配器类型表达式。
    as_: Option<Type>,
    /// `encode_as`（仅编码）适配器类型表达式。
    encode_as_: Option<Type>,
    /// `decode_as`（仅解码）适配器类型表达式。
    decode_as_: Option<Type>,
}

/// 字段/variant 级 `#[denco(...)]` 属性。
struct FieldAttrs {
    rename: Option<String>,
    aliases: Vec<String>,
    tag: Option<u32>,
    default: bool,
    skip: bool,
    /// `as`（双向）适配器类型表达式。
    as_: Option<Type>,
    /// `encode_as`（仅编码）适配器类型表达式。
    encode_as_: Option<Type>,
    /// `decode_as`（仅解码）适配器类型表达式。
    decode_as_: Option<Type>,
}

/// 字段 / payload 位置的适配器属性（`as` / `encode_as` / `decode_as`）。
///
/// `_` 已在解析期解析为 `::abs_denco::message::adapters::Same`；
/// `encode_` / `decode_` 是**方向生效后**的结果：`as` 同时写入两侧，
/// `encode_as` / `decode_as` 只写对应侧。
#[derive(Clone, Default)]
pub(crate) struct AdapterAttrs {
    /// 编码方向适配器（`encode_as` 或 `as`）。
    pub encode_: Option<Type>,
    /// 解码方向适配器（`decode_as` 或 `as`）。
    pub decode_: Option<Type>,
}

impl AdapterAttrs {
    /// 是否没有任何适配器属性。
    pub(crate) fn is_empty_(&self) -> bool {
        self.encode_.is_none() && self.decode_.is_none()
    }
}

impl FieldAttrs {
    /// 把 `as` / `encode_as` / `decode_as` 合并成显式声明的方向适配器属性。
    ///
    /// 这里只反映**显式**声明的方向；单侧适配器的未指定方向由
    /// [`analyze_adapter_field_`] 决定（用户类型补 `Same`、内置/容器走 schema）。
    fn adapter_attrs_(&self) -> AdapterAttrs {
        AdapterAttrs {
            encode_: self.encode_as_.clone().or_else(|| self.as_.clone()),
            decode_: self.decode_as_.clone().or_else(|| self.as_.clone()),
        }
    }

    /// 是否存在任一适配器属性（`as` / `encode_as` / `decode_as`）。
    fn has_adapter_attr_(&self) -> bool {
        self.as_.is_some() || self.encode_as_.is_some() || self.decode_as_.is_some()
    }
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
        tag_width_explicit: false,
        decoder_name: None,
        encoder_name: None,
        untagged: UntaggedMode::Auto,
        as_: None,
        encode_as_: None,
        decode_as_: None,
    };
    for_each_denco_attr_(attrs, |meta| {
        if meta.path.is_ident("tag_width") {
            out.tag_width_explicit = true;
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
        } else if meta.path.is_ident("tagged") {
            if out.untagged == UntaggedMode::Untagged {
                return Err(meta.error("#[denco(tagged)] 与 #[denco(untagged)] 不能同时使用"));
            }
            out.untagged = UntaggedMode::Tagged;
        } else if meta.path.is_ident("untagged") {
            if out.untagged == UntaggedMode::Tagged {
                return Err(meta.error("#[denco(tagged)] 与 #[denco(untagged)] 不能同时使用"));
            }
            out.untagged = UntaggedMode::Untagged;
        } else if meta.path.is_ident("decoder") {
            let text: LitStr = meta.value()?.parse()?;
            out.decoder_name = Some(Ident::new(&text.value(), text.span()));
        } else if meta.path.is_ident("encoder") {
            let text: LitStr = meta.value()?.parse()?;
            out.encoder_name = Some(Ident::new(&text.value(), text.span()));
        } else if meta.path.is_ident("as") {
            let ty: Type = meta.value()?.parse()?;
            out.as_ = Some(resolve_adapter_type_(&ty)?);
        } else if meta.path.is_ident("encode_as") {
            let ty: Type = meta.value()?.parse()?;
            out.encode_as_ = Some(resolve_adapter_type_(&ty)?);
        } else if meta.path.is_ident("decode_as") {
            let ty: Type = meta.value()?.parse()?;
            out.decode_as_ = Some(resolve_adapter_type_(&ty)?);
        } else {
            return Err(meta.error("未知的类型级 denco 属性"));
        }
        Ok(())
    })?;
    if out.as_.is_some() && (out.encode_as_.is_some() || out.decode_as_.is_some()) {
        return Err(Error::new(
            zyn::proc_macro2::Span::call_site(),
            "#[denco(as = ...)] 不能与 #[denco(encode_as = ...)] / #[denco(decode_as = ...)] 同时使用",
        ));
    }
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
        as_: None,
        encode_as_: None,
        decode_as_: None,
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
        } else if meta.path.is_ident("as") {
            let ty: Type = meta.value()?.parse()?;
            out.as_ = Some(resolve_adapter_type_(&ty)?);
        } else if meta.path.is_ident("encode_as") {
            let ty: Type = meta.value()?.parse()?;
            out.encode_as_ = Some(resolve_adapter_type_(&ty)?);
        } else if meta.path.is_ident("decode_as") {
            let ty: Type = meta.value()?.parse()?;
            out.decode_as_ = Some(resolve_adapter_type_(&ty)?);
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
    if out.as_.is_some() && (out.encode_as_.is_some() || out.decode_as_.is_some()) {
        return Err(Error::new(
            zyn::proc_macro2::Span::call_site(),
            "#[denco(as = ...)] 不能与 #[denco(encode_as = ...)] / #[denco(decode_as = ...)] 同时使用",
        ));
    }
    if out.skip && (out.as_.is_some() || out.encode_as_.is_some() || out.decode_as_.is_some()) {
        return Err(Error::new(
            zyn::proc_macro2::Span::call_site(),
            "#[denco(skip)] 不能与适配器属性（as / encode_as / decode_as）同时使用",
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

/// 把适配器类型表达式中的 `_`（`syn::Type::Infer`）递归解析为
/// `::abs_denco::message::adapters::Same`。
///
/// 支持路径泛型实参 / 元组 / 数组 / 切片 / 引用 / 括号 / 指针等常见组合
/// （`Vec<Hex>`、`BTreeMap<_, Vec<DisplayFromStr>>`、`Option<DisplayFromStr>`、
/// `[Hex; 4]`、`(DisplayFromStr, Same)`）；其它类型形式报编译错误。
pub(crate) fn resolve_adapter_type_(ty: &Type) -> Result<Type> {
    match ty {
        Type::Infer(_) => Ok(zyn::syn::parse_quote!(::abs_denco::message::adapters::Same)),
        Type::Path(path) => {
            let mut path = path.clone();
            if let Some(segment) = path.path.segments.last_mut() {
                match &mut segment.arguments {
                    PathArguments::None => {}
                    PathArguments::AngleBracketed(args) => {
                        for arg in &mut args.args {
                            if let GenericArgument::Type(inner) = arg {
                                *inner = resolve_adapter_type_(inner)?;
                            }
                        }
                    }
                    PathArguments::Parenthesized(_) => {}
                }
            }
            Ok(Type::Path(path))
        }
        Type::Tuple(tuple) => {
            let mut tuple = tuple.clone();
            for elem in &mut tuple.elems {
                *elem = resolve_adapter_type_(elem)?;
            }
            Ok(Type::Tuple(tuple))
        }
        Type::Array(array) => {
            let mut array = array.clone();
            array.elem = Box::new(resolve_adapter_type_(&array.elem)?);
            Ok(Type::Array(array))
        }
        Type::Slice(slice) => {
            let mut slice = slice.clone();
            slice.elem = Box::new(resolve_adapter_type_(&slice.elem)?);
            Ok(Type::Slice(slice))
        }
        Type::Reference(reference) => {
            let mut reference = reference.clone();
            reference.elem = Box::new(resolve_adapter_type_(&reference.elem)?);
            Ok(Type::Reference(reference))
        }
        Type::Paren(paren) => {
            let mut paren = paren.clone();
            paren.elem = Box::new(resolve_adapter_type_(&paren.elem)?);
            Ok(Type::Paren(paren))
        }
        Type::Group(group) => {
            let mut group = group.clone();
            group.elem = Box::new(resolve_adapter_type_(&group.elem)?);
            Ok(Type::Group(group))
        }
        Type::Ptr(ptr) => {
            let mut ptr = ptr.clone();
            ptr.elem = Box::new(resolve_adapter_type_(&ptr.elem)?);
            Ok(Type::Ptr(ptr))
        }
        other => Err(Error::new_spanned(
            other,
            "denco 适配器属性只支持类型表达式（路径 / 元组 / 数组 / 切片 / 引用等组合）",
        )),
    }
}

/// `Same` 适配器的规范路径（用于单侧适配器未指定方向时委托目标类型自身 codec）。
fn same_adapter_type_() -> Type {
    zyn::syn::parse_quote!(::abs_denco::message::adapters::Same)
}

/// 适配器类型是否就是 `Same`（`_` 解析结果或显式 `Same`）。
///
/// 类型级 `#[denco(as = _)]` 的语义是「走自身 codec」，因此不生成转发 impl，
/// 直接使用自身 schema 的 `TrEncode` / `TrDecode`（否则会与 `Same` 互相递归）。
pub(crate) fn is_same_adapter_(ty: &Type) -> bool {
    path_last_ident_(ty).is_some_and(|ident| ident == "Same")
}

/// 类型是否语法上是 `Option<...>`（用于适配器字段的 presence 判定）。
pub(crate) fn is_option_ty_(ty: &Type) -> bool {
    path_last_ident_(ty).is_some_and(|ident| ident == "Option")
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

/// `Box<[u8]>` / `Rc<[u8], A>` 等 u8 owned 切片在 wire 上是 **Bytes 单值**
/// 特判（[`Node::owned_slice_leaf_parts_`] 映射回 `LeafKind::Bytes`），不参与
/// 序列子机。作为容器元素 / 数组元素 / map value 出现时语义不明确，保持拒绝；
/// 错误消息用节点的 [`ElemPosition`] 描述定位（S4 起该位置的读取用途之一）。
fn reject_owned_bytes_single_(node: &Node, ty: &Type) -> Result<()> {
    if matches!(node.owned_slice_leaf_parts_(), Some((_, LeafKind::Bytes))) {
        let position = node.site_.position_.description_();
        return Err(Error::new_spanned(
            ty,
            format!(
                "denco derive 暂不支持 `Box<[u8]>` / `Rc<[u8], A>` / `Arc<[u8], A>` 作为{position}（Bytes 单值不参与嵌套容器；请改用 `Vec<u8>` 元素或展开为多字段）"
            ),
        ));
    }
    Ok(())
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

/// struct 字段里是否存在借用输出字段（`#[denco(skip)]` / `PhantomData<T>` 字段不参与）。
pub(crate) fn struct_has_borrowed_(struct_schema: &StructSchema) -> bool {
    struct_schema
        .fields
        .iter()
        .any(|field| field.presence != Presence::Skipped && field.node.contains_borrow_())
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

/// 分析自由 map 的 key 类型。
///
/// 内置叶子（String / 整数标量）沿用 `Wire::Leaf`；其它类型按已派生用户类型
/// 处理（`Wire::User`），其 wire 形状由 `TrMapKey`（候选 kind 集合）与
/// `TrDecode`（key 子机）声明，合规性由生成物的 trait 约束在编译期检查。
/// `Option` / 借用 / 泛型参数（`Wire::Delegate`）等当前阶段仍拒绝。
fn analyze_map_key_(ty: &Type, scope: &GenericScope<'_>) -> Result<Node> {
    if let Some(kind) = leaf_kind_(ty) {
        if !is_map_key_kind_(kind) {
            return Err(Error::new_spanned(
                ty,
                "denco derive 的 map key 只支持 String 与整数标量",
            ));
        }
        return Ok(map_key_node_(Wire::Leaf(kind)));
    }
    let analyzed = analyze_node_(ty, scope, ElemPosition::MapKey)?;
    if analyzed.optional {
        return Err(Error::new_spanned(
            ty,
            "denco derive 的 map key 不支持 Option（map key 没有 null 表示）",
        ));
    }
    if analyzed.node.contains_borrow_() {
        return Err(Error::new_spanned(
            ty,
            "denco derive 的 map key 不支持借用类型",
        ));
    }
    match &analyzed.node.wire_ {
        Wire::User => Ok(analyzed.node),
        Wire::Delegate => Err(Error::new_spanned(
            ty,
            "denco derive 的 map key 暂不支持泛型参数：key 必须是具体类型，并实现 TrMapKey / TrDecode",
        )),
        _ => Err(Error::new_spanned(
            ty,
            "denco derive 的 map key 只支持 String / 整数标量，或叶子形状的用户类型（无 tag 叶子 enum）",
        )),
    }
}

/// 字段 / 元素类型分析结果：外层是否 `Option` + 递归 wire 树节点。
///
/// 树节点自身记录位置语义、allocator（[`ElemSite::alloc_`]）与借用策略
/// （[`ElemSite::borrow_`]），因此不再有独立的「扁平 wire 形态 + 内层
/// allocator」字段；`optional` 只表示该位置外层 `Option`（与
/// `site_.optional_` 同步，便于 presence 判定）。
struct AnalyzedNode {
    optional: bool,
    node: Node,
}

impl AnalyzedNode {
    /// 该节点自身构造用的 allocator（容器 / `String<A>` / owned 切片 / 包装）。
    fn allocator_(&self) -> AllocatorKind {
        self.node.site_.alloc_.clone()
    }
}

/// 构造一个 wire 树节点（位置 + 可选性 + allocator + 借用策略）。
fn tree_node_(
    wire: Wire,
    position: ElemPosition,
    optional: bool,
    allocator: AllocatorKind,
    borrow: BorrowPlan,
) -> Node {
    Node {
        site_: ElemSite {
            position_: position,
            optional_: optional,
            alloc_: allocator,
            borrow_: borrow,
        },
        wire_: wire,
    }
}

/// 适配器字段 / payload 的合成 wire 节点。
///
/// 适配器位置在父机看来是不透明子机（wire 结构由适配器决定），因此节点统一
/// 记为 [`Wire::User`]，生成器据此走 child 子机路径；presence / optional 仍由
/// 字段声明类型（是否 `Option<...>`）与 `#[denco(default)]` 决定。
fn adapter_node_(position: ElemPosition, optional: bool) -> Node {
    tree_node_(
        Wire::User,
        position,
        optional,
        AllocatorKind::None,
        BorrowPlan::Owned,
    )
}

/// 解析带适配器属性的字段 / payload 元素，并确定两个方向的最终适配器。
///
/// - 双向都有显式适配器（`as` 或 `encode_as` + `decode_as`）：不展开 wire，节点
///   记为不透明 `Wire::User`（声明类型语法上是 `Option<...>` 时 `optional = true`）；
/// - 只有单侧显式适配器：另一方向先尝试按正常 schema 展开：
///   - 字段类型是**普通用户类型**（`Wire::User` 且非 `Option`）或无法按 schema
///     分析（例如手写 codec 类型）：未指定方向用 `Same` 适配器委托目标类型自身
///     `TrEncode` / `TrDecode`（避免调用不存在的 inherent 入口）；
///   - 字段类型是内置叶子 / 容器 / `Option<...>` 等：保持 schema 展开，只有指定
///     方向走适配器（这些类型通常没有自身 `TrDecode<Self>`）。
fn analyze_adapter_field_(
    adapter: &mut AdapterAttrs,
    ty: &Type,
    scope: &GenericScope<'_>,
    position: ElemPosition,
) -> Result<AnalyzedNode> {
    if adapter.is_empty_() {
        return analyze_node_(ty, scope, position);
    }
    if adapter.encode_.is_some() && adapter.decode_.is_some() {
        let optional = is_option_ty_(ty);
        return Ok(AnalyzedNode {
            optional,
            node: adapter_node_(position, optional),
        });
    }
    // 单侧适配器：先尝试正常 schema 展开。
    match analyze_node_(ty, scope, position) {
        Ok(analyzed) if !(analyzed.node.is_user_() && !analyzed.optional) => Ok(analyzed),
        _ => {
            let same = same_adapter_type_();
            if adapter.encode_.is_none() {
                adapter.encode_ = Some(same.clone());
            }
            if adapter.decode_.is_none() {
                adapter.decode_ = Some(same);
            }
            let optional = is_option_ty_(ty);
            Ok(AnalyzedNode {
                optional,
                node: adapter_node_(position, optional),
            })
        }
    }
}

/// 把分析结果标记为「外层 `Option`」：`optional` 与节点 `site_.optional_` 同步。
fn optional_node_(mut analyzed: AnalyzedNode) -> AnalyzedNode {
    analyzed.optional = true;
    analyzed.node.site_.optional_ = true;
    analyzed
}

/// 解析期泛型参数视图。
///
/// wire 分析只需要区分两类信息：
///
/// - 哪些类型参数是 allocator（容器 / `String<A>` / owned 切片的 allocator
///   归类）；
/// - 哪些名字是泛型参数——它们不能直接出现在 wire 上，因为 derive 展开期
///   无法得知其 wire 结构（状态机层泛型支持待定，见 issue #17 方案 B）。
#[derive(Clone, Copy)]
pub(crate) struct GenericScope<'a> {
    /// 全部类型参数 ident（含 allocator 与普通类型参数）。
    pub(crate) type_params_: &'a [Ident],
    /// const 参数 ident。
    pub(crate) const_params_: &'a [Ident],
    /// allocator 类类型参数 ident。
    pub(crate) allocator_params_: &'a [Ident],
}

/// 分析字段 / 元素类型并构造递归 wire 树节点（S3 起是唯一 schema 表示）。
///
/// `position` 是该节点在父结构里的语义位置；递归子节点的位置由容器位置语义
/// 决定（序列元素 → [`ElemPosition::SeqElem`]，数组元素 →
/// [`ElemPosition::ArrayElem`]，map key/value → `MapKey` / `MapValue`，包装内部
/// → `WrapperInner`）。门禁 / 错误消息 / span 与 S1 扁平分析保持一致（S3 不
/// 放开新形态）。
fn analyze_node_(
    ty: &Type,
    scope: &GenericScope<'_>,
    position: ElemPosition,
) -> Result<AnalyzedNode> {
    // A（#17）：普通类型参数 / const 参数可以出现在声明与 `where` 子句里。
    //
    // B（#17 方案 B）：**非 allocator 类型参数**作为「直接字段 / payload」时
    // 记成 [`Wire::Delegate`]——父机不展开其 wire，而是在入口用
    // `TrEncode` / `TrDecode` 构造子机、转发动作 / 事件。其它位置（`Option<B>`、
    // `Vec<B>`、`Box<B>`、map value 等）仍无法确定 null / 元素形态，保留报错。
    if let Type::Path(path) = ty
        && path.qself.is_none()
        && let Some(first) = path.path.segments.first()
        && (scope.type_params_.contains(&first.ident) || scope.const_params_.contains(&first.ident))
    {
        let ident = &first.ident;
        if scope.const_params_.contains(ident) {
            return Err(Error::new_spanned(
                ty,
                format!("denco derive 暂不支持 const 泛型参数 `{ident}` 作为 wire 类型"),
            ));
        }
        if scope.allocator_params_.contains(ident) {
            return Err(Error::new_spanned(
                ty,
                format!(
                    "denco derive 的 allocator 类型参数 `{ident}` 不能作为字段 / payload 类型；请改用具体容器（如 `Vec<u8, {ident}>`）"
                ),
            ));
        }
        let direct = matches!(
            position,
            ElemPosition::Field
                | ElemPosition::EnumNewtypePayload
                | ElemPosition::EnumTupleElem
                | ElemPosition::EnumStructField
        );
        if !direct {
            return Err(Error::new_spanned(
                ty,
                format!(
                    "denco derive 的泛型委托目前只支持直接字段 / enum payload 类型（`{ident}`）；`Option<{ident}>`、`Vec<{ident}>`、`Box<{ident}>`、map value 等位置留后续阶段"
                ),
            ));
        }
        return Ok(AnalyzedNode {
            optional: false,
            node: tree_node_(
                Wire::Delegate,
                position,
                false,
                AllocatorKind::None,
                BorrowPlan::Owned,
            ),
        });
    }
    // `PhantomData<...>`：只允许作为 struct 字段（`struct_schema_` 自动按无 wire
    // 的跳过字段处理）；容器元素 / enum payload 等位置没有 wire 语义。
    if is_phantom_data_(ty) {
        return Err(Error::new_spanned(
            ty,
            "`PhantomData` 只能作为 struct 字段（自动不参与 wire / 扫描）；不能作为容器元素或 enum payload",
        ));
    }
    // `()`（unit）
    if let Type::Tuple(tuple) = ty
        && tuple.elems.is_empty()
    {
        return Ok(AnalyzedNode {
            optional: false,
            node: tree_node_(
                leaf_wire_(LeafKind::Unit),
                position,
                false,
                AllocatorKind::None,
                BorrowPlan::Owned,
            ),
        });
    }
    // 定长数组 `[T; N]`：元素可以是 leaf / 借用 leaf / 借用切片 / 用户类型 /
    // 任意受支持的嵌套容器（S4 起任意位置组合；数组本身是定长槽）。
    if let Type::Array(array) = ty {
        let element = analyze_node_(&array.elem, scope, ElemPosition::ArrayElem)?;
        if element.optional {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持 Option<...> 作为数组元素",
            ));
        }
        let len = array_len_(&array.len)?;
        reject_owned_bytes_single_(&element.node, ty)?;
        return Ok(AnalyzedNode {
            optional: false,
            node: tree_node_(
                Wire::Array {
                    len,
                    elem: Box::new(element.node),
                },
                position,
                false,
                AllocatorKind::None,
                BorrowPlan::Owned,
            ),
        });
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
                return Ok(AnalyzedNode {
                    optional: false,
                    node: tree_node_(
                        Wire::Bytes { mutable },
                        position,
                        false,
                        AllocatorKind::None,
                        BorrowPlan::CopyIntoArena,
                    ),
                });
            }
            let element = analyze_node_(&slice.elem, scope, ElemPosition::SeqElem)?;
            if element.optional {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 Option<...> 作为借用切片元素",
                ));
            }
            if element.node.leaf_kind_().is_none() && !element.node.is_user_() {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持嵌套容器作为借用切片元素",
                ));
            }
            return Ok(AnalyzedNode {
                optional: false,
                node: tree_node_(
                    Wire::Slice {
                        mutable,
                        elem: Box::new(element.node),
                    },
                    position,
                    false,
                    AllocatorKind::None,
                    BorrowPlan::AccumulateAndLeak,
                ),
            });
        }
        if path_last_ident_(&reference.elem).is_some_and(|ident| ident == "str") {
            if mutable {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 `&mut str`（只支持 `&'a str` / `&'a [T]` / `&'a mut [T]`）",
                ));
            }
            return Ok(AnalyzedNode {
                optional: false,
                node: tree_node_(
                    Wire::Str,
                    position,
                    false,
                    AllocatorKind::None,
                    BorrowPlan::CopyIntoArena,
                ),
            });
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
    // Option<T>：外层 optional；树节点沿用内部分析结果。
    if ident == "Option" {
        let [inner] = args.as_slice() else {
            return Err(Error::new_spanned(ty, "Option 必须恰好有一个类型实参"));
        };
        let inner_analyzed = analyze_node_(inner, scope, position)?;
        if inner_analyzed.optional {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持 Option<Option<T>>（三态表示仍待定）",
            ));
        }
        if inner_analyzed.node.is_delegate_() {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持 Option<泛型参数> 的委托（null 与值形态需要在派生期可知）；请把字段改成必填的 `B`，或使用具体类型",
            ));
        }
        return Ok(optional_node_(inner_analyzed));
    }
    // 序列 / 集合容器：
    // - `Vec<T>` / `VecDeque<T>` / `LinkedList<T>` / `BinaryHeap<T>`：可选 allocator；
    // - `BTreeSet<T>` / `BTreeSet<T, A>`：可选 allocator；
    // - `HashSet<T>` / `HashSet<T, S>` / `HashSet<T, S, A>`：可选 hasher 与 allocator。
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
        let max_args = if container == SeqContainerKind::HashSet {
            3usize
        } else {
            2usize
        };
        if args.len() > max_args {
            let message = if container == SeqContainerKind::HashSet {
                "denco derive 的 HashSet 最多支持 T、hasher S 与 allocator A 三个类型实参"
            } else {
                "denco derive 的序列容器最多支持一个元素类型与一个 allocator 实参"
            };
            return Err(Error::new_spanned(ty, message));
        }
        // HashSet 的第 2 个实参是 hasher（`HashSet<T, S>`），第 3 个才是
        // allocator；BTreeSet 与其它序列容器的第 2 个实参是 allocator。
        let (hasher, allocator) = if container == SeqContainerKind::HashSet {
            (
                args.get(1usize).map(|ty| (*ty).clone()),
                args.get(2usize)
                    .map(|allocator| classify_allocator_(allocator, scope.allocator_params_))
                    .unwrap_or(AllocatorKind::None),
            )
        } else {
            (
                None,
                args.get(1usize)
                    .map(|allocator| classify_allocator_(allocator, scope.allocator_params_))
                    .unwrap_or(AllocatorKind::None),
            )
        };
        // 只有 `Vec<u8>` 映射 Bytes（与既有约定一致）；其余容器 u8 仍是元素序列。
        if container == SeqContainerKind::Vec && is_u8_(first) {
            return Ok(AnalyzedNode {
                optional: false,
                node: tree_node_(
                    Wire::Bytes { mutable: false },
                    position,
                    false,
                    allocator,
                    BorrowPlan::Owned,
                ),
            });
        }
        let element = analyze_node_(first, scope, ElemPosition::SeqElem)?;
        if container.is_set_() && element.optional {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持 Option<...> 作为集合元素",
            ));
        }
        // 序列元素是自由 map：`Vec<BTreeMap<K, V>>` /
        // `Vec<Option<BTreeMap<K, V>>>`。集合 / 堆不接受 map 元素；map 的
        // allocator 参数仍不支持。
        if element.node.map_parts_().is_some() {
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
            if !element.node.site_.alloc_.is_none_() {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 map 元素的显式 allocator（如 Vec<BTreeMap<K, V, A>>，属 P3）",
                ));
            }
        }
        // S4：其余元素形态（leaf / 借用 leaf / 借用切片 / 用户类型 / 任意深度
        // 嵌套容器）全部递归接受；`Option<...>` 元素已在上方按容器种类拒绝。
        reject_owned_bytes_single_(&element.node, ty)?;
        return Ok(AnalyzedNode {
            optional: false,
            node: tree_node_(
                container_wire_(container, Box::new(element.node), hasher),
                position,
                false,
                allocator,
                BorrowPlan::Owned,
            ),
        });
    }
    // 自由 map 容器 `BTreeMap<K, V>` / `BTreeMap<K, V, A>` /
    // `HashMap<K, V, S>`（BTreeMap 支持显式 allocator；HashMap 的 allocator
    // 仍不支持；value 支持 leaf 与已派生用户类型）。
    let map_container = match ident.to_string().as_str() {
        "BTreeMap" => Some(MapContainerKind::BTreeMap),
        "HashMap" => Some(MapContainerKind::HashMap),
        _ => None,
    };
    if let Some(container) = map_container {
        // BTreeMap<K, V[, A]>：最多 3 个实参，第 3 个是 allocator；
        // HashMap<K, V[, S[, A]]>：最多 4 个实参，第 3 个是 hasher、第 4 个是
        // allocator。
        let max_args = if container == MapContainerKind::HashMap {
            4usize
        } else {
            3usize
        };
        if args.len() < 2usize || args.len() > max_args {
            let message = if container == MapContainerKind::BTreeMap {
                "denco derive 的 map 需要 K, V（BTreeMap 可选 allocator A）；最多三个类型实参"
            } else {
                "denco derive 的 map 需要 K, V（HashMap 可选 hasher S 与 allocator A）；最多四个类型实参"
            };
            return Err(Error::new_spanned(ty, message));
        }
        let (hasher, allocator) = if container == MapContainerKind::HashMap {
            (
                args.get(2usize).map(|ty| (*ty).clone()),
                args.get(3usize)
                    .map(|allocator| classify_allocator_(allocator, scope.allocator_params_))
                    .unwrap_or(AllocatorKind::None),
            )
        } else {
            (
                None,
                args.get(2usize)
                    .map(|allocator| classify_allocator_(allocator, scope.allocator_params_))
                    .unwrap_or(AllocatorKind::None),
            )
        };
        let key_ty = args[0usize];
        let value_ty = args[1usize];
        let key = analyze_map_key_(key_ty, scope)?;
        let value = analyze_node_(value_ty, scope, ElemPosition::MapValue)?;
        if value.optional {
            return Err(Error::new_spanned(
                value_ty,
                "denco derive 暂不支持 Option<...> 作为 map value",
            ));
        }
        // 语义未定项保持拒绝：map value 位置不允许任何深度的借用输出
        // （借用 leaf / 借用切片 / 含借用的容器）。
        if value.node.contains_borrow_() {
            return Err(Error::new_spanned(
                value_ty,
                "denco derive 暂不支持 map value 位置的借用类型（map 内借用的后续阶段；struct 字段 / 容器元素 / 数组元素 / 包装内部已支持）",
            ));
        }
        reject_owned_bytes_single_(&value.node, value_ty)?;
        // S4：value 可以是 leaf / 用户类型 / 任意深度嵌套容器（序列 / 集合 /
        // 自由 map / 数组 / owned 切片）。
        return Ok(AnalyzedNode {
            optional: false,
            node: tree_node_(
                Wire::Map {
                    container,
                    key: Box::new(key),
                    value: Box::new(value.node),
                    hasher,
                },
                position,
                false,
                allocator,
                BorrowPlan::Owned,
            ),
        });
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
            .map(|allocator| classify_allocator_(allocator, scope.allocator_params_))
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
            let inner = analyze_node_(first, scope, ElemPosition::WrapperInner)?;
            if inner.optional {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 Option<...> 作为包装容器元素",
                ));
            }
            // P3-5b：包装内部是借用 leaf（`Box<&'a str>` / `Arc<&'a [u8]>`）。
            // 内部借用值先即时拷贝进 arena，再由包装容器自身的 allocator 装箱。
            if inner.node.borrowed_leaf_().is_some() {
                return Ok(AnalyzedNode {
                    optional: false,
                    node: tree_node_(
                        Wire::Wrapper {
                            container: wrapper,
                            inner: Box::new(inner.node),
                        },
                        position,
                        false,
                        allocator,
                        BorrowPlan::Owned,
                    ),
                });
            }
            // S4：包装内部放开借用切片（`Box<&'l [T]>` / `Arc<&'l [u8]>` 等）；
            // 借用切片子机递归组合，内部借用值累积后 leak，再由包装 allocator
            // 装箱。其余借用容器 / 嵌套容器仍保持拒绝（语义未定）。
            if inner.node.slice_parts_().is_some() {
                return Ok(AnalyzedNode {
                    optional: false,
                    node: tree_node_(
                        Wire::Wrapper {
                            container: wrapper,
                            inner: Box::new(inner.node),
                        },
                        position,
                        false,
                        allocator,
                        BorrowPlan::Owned,
                    ),
                });
            }
            if inner.node.is_borrowed_() {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持该借用形态作为包装容器内部（只放开 `&'a str` / `&'a [u8]` 借用 leaf 与 `&'a [T]` 借用切片）",
                ));
            }
            if inner.node.leaf_kind_().is_none() && !inner.node.is_user_() {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 的 Box/Rc/Arc 元素只支持 leaf 或已派生用户类型（切片形式为 owned 切片容器）",
                ));
            }
            return Ok(AnalyzedNode {
                optional: false,
                node: tree_node_(
                    Wire::Wrapper {
                        container: wrapper,
                        inner: Box::new(inner.node),
                    },
                    position,
                    false,
                    allocator,
                    BorrowPlan::Owned,
                ),
            });
        };
        // `u8` 元素按既有约定映射为 Bytes 单值：树里记录元素类型 `u8`
        // （生成器经 `owned_slice_leaf_parts_` 映射回 Bytes）。
        let elem_wire = if is_u8_(&slice.elem) {
            Wire::Leaf(LeafKind::U8)
        } else if let Some(kind) = leaf_kind_(&slice.elem) {
            Wire::Leaf(kind)
        } else {
            Wire::User
        };
        return Ok(AnalyzedNode {
            optional: false,
            node: tree_node_(
                Wire::OwnedSlice {
                    container,
                    elem: Box::new(owned_elem_(elem_wire, ElemPosition::SeqElem)),
                },
                position,
                false,
                allocator,
                BorrowPlan::Owned,
            ),
        });
    }
    // 标量 / String（`abs_str::String<A>` 也走 leaf；其 allocator 实参记录成
    // `AllocatorKind`，解码侧改经 provider 构造，不再依赖
    // `String<A>: From<&str>` 隐含的 `A: Default` 约束。
    if let Some(kind) = leaf_kind_(ty) {
        let allocator = if kind == LeafKind::String {
            match args.as_slice() {
                [] => AllocatorKind::None,
                [allocator] => classify_allocator_(allocator, scope.allocator_params_),
                _ => {
                    return Err(Error::new_spanned(
                        ty,
                        "denco derive 的 String 最多支持一个 allocator 泛型实参",
                    ));
                }
            }
        } else {
            AllocatorKind::None
        };
        return Ok(AnalyzedNode {
            optional: false,
            node: tree_node_(
                leaf_wire_(kind),
                position,
                false,
                allocator,
                BorrowPlan::Owned,
            ),
        });
    }
    // 其余视为已派生用户类型。P2 起允许带泛型实参（allocator 泛型用户类型，
    // 如 `Foo<A>`），实参必须是本类型声明的 allocator 类型参数；A（#17）起
    // 普通泛型参数会被解析并转发，但作为用户类型实参仍无法确定 wire，需要
    // 专门的错误信息（否则会落到「必须是 allocator」的笼统错误）。
    for arg in &args {
        let Some(arg_ident) = path_last_ident_(arg) else {
            return Err(Error::new_spanned(
                ty,
                "denco derive 的泛型用户类型实参必须是本类型声明的 allocator 类型参数",
            ));
        };
        if scope
            .allocator_params_
            .iter()
            .any(|param| param == arg_ident)
        {
            continue;
        }
        // 具体 `Global` 实参（`Value<Global>` / `Recording<Global>` 等手写 codec
        // 用户类型）是固定的默认 allocator：子机走旧的 `denco_decoder` 入口即可，
        // 不需要父类型声明 allocator 参数。
        if arg_ident == "Global" {
            continue;
        }
        if scope.type_params_.contains(arg_ident) || scope.const_params_.contains(arg_ident) {
            return Err(Error::new_spanned(
                ty,
                format!(
                    "denco derive 暂不支持把泛型参数 `{arg_ident}` 作为用户类型的泛型实参：其 wire 结构在派生期不可知（类型状态机层泛型支持待定，见 issue #17 方案 B）"
                ),
            ));
        }
        return Err(Error::new_spanned(
            ty,
            "denco derive 的泛型用户类型实参必须是本类型声明的 allocator 类型参数",
        ));
    }
    Ok(AnalyzedNode {
        optional: false,
        node: tree_node_(
            Wire::User,
            position,
            false,
            AllocatorKind::None,
            BorrowPlan::Owned,
        ),
    })
}

/// 构造 enum payload 元素 schema（携带递归 wire 树节点）。
fn payload_element_(ty: Type, analyzed: AnalyzedNode, adapter_: AdapterAttrs) -> PayloadElement {
    let allocator = analyzed.allocator_();
    PayloadElement {
        ty,
        allocator,
        node: analyzed.node,
        adapter_,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// struct / enum 解析
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 解析 struct 字段列表为 `StructSchema`。
///
/// `position` 是该字段集合在父结构里的位置（顶层 struct 字段传
/// [`ElemPosition::Field`]，enum struct variant 字段传
/// [`ElemPosition::EnumStructField`]），只影响递归 wire 树的位置语义。
///
/// 顶层 tuple struct（`struct Pair(T0, T1)`）按位置编码成序列：字段 `name` 为
/// `"0"` / `"1"`…，`tuple_index_` 记录下标，生成侧用下标访问成员（见
/// [`FieldSchema::member_tokens_`]）。enum 的 tuple variant 不走本函数。
fn struct_schema_(
    fields: &Fields,
    width: SchemaTagWidth,
    owner: &Ident,
    scope: &GenericScope<'_>,
    position: ElemPosition,
) -> Result<StructSchema> {
    let (field_list, tuple_mode): (Vec<Field>, bool) = match fields {
        Fields::Named(named) => (named.named.iter().cloned().collect(), false),
        Fields::Unnamed(unnamed) if position == ElemPosition::Field => {
            (unnamed.unnamed.iter().cloned().collect(), true)
        }
        Fields::Unnamed(_) => {
            return Err(Error::new_spanned(
                owner,
                "denco derive 的 enum tuple variant 由 variant 解析路径处理，不能作为 struct 字段列表解析",
            ));
        }
        Fields::Unit => {
            return Err(Error::new_spanned(
                owner,
                "denco derive 暂不支持 unit struct（无字段结构体）；请使用具名字段 struct 或 tuple struct",
            ));
        }
    };
    let mut parsed: Vec<(Field, FieldAttrs, AnalyzedNode, AdapterAttrs)> = Vec::new();
    for field in &field_list {
        let attrs = field_attrs_(&field.attrs)?;
        if tuple_mode {
            if attrs.rename.is_some() || !attrs.aliases.is_empty() || attrs.tag.is_some() {
                return Err(Error::new_spanned(
                    field,
                    "tuple struct 字段按位置编码为序列，不支持 rename / alias / tag 属性",
                ));
            }
            if attrs.default {
                return Err(Error::new_spanned(
                    field,
                    "tuple struct 字段按位置固定成序列，不支持 #[denco(default)]（可选字段请使用 Option<T>）",
                ));
            }
        }
        // `PhantomData<T>` 字段没有 wire 语义：自动「不参与 wire、不参与扫描」，
        // 不需要 `#[denco(skip)]`。它常用于给只有借用字段的类型占住 allocator
        // 参数，或纯标记；`#[denco(skip)]` 的既有语义（不上 wire + Default）不变。
        let is_phantom = is_phantom_data_(&field.ty);
        if is_phantom && attrs.default {
            return Err(Error::new_spanned(
                &field.ty,
                "`PhantomData` 字段自动跳过，不能与 `#[denco(default)]` 同用",
            ));
        }
        let mut adapter = attrs.adapter_attrs_();
        if is_phantom && attrs.has_adapter_attr_() {
            return Err(Error::new_spanned(
                &field.ty,
                "`PhantomData` 字段自动跳过，不能带适配器属性（as / encode_as / decode_as）",
            ));
        }
        let analyzed = if is_phantom {
            AnalyzedNode {
                optional: false,
                node: tree_node_(
                    leaf_wire_(LeafKind::Unit),
                    position,
                    false,
                    AllocatorKind::None,
                    BorrowPlan::Owned,
                ),
            }
        } else {
            analyze_adapter_field_(&mut adapter, &field.ty, scope, position)?
        };
        parsed.push((field.clone(), attrs, analyzed, adapter));
    }
    let names: Vec<String> = parsed
        .iter()
        .enumerate()
        .map(|(index, (field, attrs, _, _))| {
            if tuple_mode {
                format!("{index}")
            } else {
                let ident = field.ident.as_ref().expect("具名字段必有 ident");
                attrs
                    .rename
                    .clone()
                    .unwrap_or_else(|| canonical_name_(ident))
            }
        })
        .collect();
    let explicit: Vec<Option<u32>> = parsed
        .iter()
        .map(|(field, attrs, _, _)| {
            if attrs.skip || is_phantom_data_(&field.ty) {
                None
            } else {
                attrs.tag
            }
        })
        .collect();
    // skip 字段不参与 tag 分配与碰撞检测。
    let mut tag_names: Vec<String> = Vec::new();
    let mut tag_explicit: Vec<Option<u32>> = Vec::new();
    let mut tag_index_to_field: Vec<usize> = Vec::new();
    for (index, (field, attrs, _, _)) in parsed.iter().enumerate() {
        if attrs.skip || is_phantom_data_(&field.ty) {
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
    for (index, (field, attrs, analyzed, adapter_)) in parsed.into_iter().enumerate() {
        let ident = if tuple_mode {
            format_ident!("__tuple_field_{}", index)
        } else {
            field.ident.clone().expect("具名字段必有 ident")
        };
        let presence = if attrs.skip || is_phantom_data_(&field.ty) {
            Presence::Skipped
        } else if attrs.default {
            Presence::Default
        } else if analyzed.optional {
            Presence::Optional
        } else {
            Presence::Required
        };
        let allocator = analyzed.allocator_();
        fields.push(FieldSchema {
            ident,
            ty: field.ty.clone(),
            name: names[index].clone(),
            aliases: attrs.aliases,
            tag: tags[index],
            presence,
            allocator,
            node: analyzed.node,
            index,
            tuple_index_: tuple_mode.then_some(index),
            adapter_,
        });
    }
    Ok(StructSchema {
        fields,
        tuple_: tuple_mode,
    })
}

/// 解析 enum variant 列表为 `EnumSchema`。
fn enum_schema_(
    variants: &zyn::syn::punctuated::Punctuated<zyn::syn::Variant, zyn::syn::Token![,]>,
    width: SchemaTagWidth,
    owner: &Ident,
    scope: &GenericScope<'_>,
) -> Result<EnumSchema> {
    let mut parsed = Vec::new();
    for variant in variants {
        let attrs = field_attrs_(&variant.attrs)?;
        let variant_adapter = attrs.adapter_attrs_();
        let shape = match &variant.fields {
            Fields::Unit => {
                if !variant_adapter.is_empty_() {
                    return Err(Error::new_spanned(
                        variant,
                        "适配器属性只能用于字段或 enum payload（unit variant 没有 payload）",
                    ));
                }
                VariantShape::Unit
            }
            Fields::Unnamed(unnamed) => {
                let mut analyzed_elements: Vec<(Type, AnalyzedNode, AdapterAttrs)> = Vec::new();
                let is_single = unnamed.unnamed.len() == 1usize;
                if is_single && !variant_adapter.is_empty_() {
                    // 允许把 newtype variant 上的适配器属性视为其唯一 payload
                    // 元素的适配器；字段自身也写了适配器时报冲突。
                    let elem_attrs =
                        field_attrs_(&unnamed.unnamed.first().expect("newtype 必有字段").attrs)?;
                    if !elem_attrs.adapter_attrs_().is_empty_() {
                        return Err(Error::new_spanned(
                            variant,
                            "适配器属性不能同时写在 variant 与 payload 字段上",
                        ));
                    }
                } else if !variant_adapter.is_empty_() {
                    return Err(Error::new_spanned(
                        variant,
                        "适配器属性只能用于字段或单个 payload 元素；tuple variant 请写在具体 payload 元素上",
                    ));
                }
                for field in &unnamed.unnamed {
                    let position = if is_single {
                        ElemPosition::EnumNewtypePayload
                    } else {
                        ElemPosition::EnumTupleElem
                    };
                    let elem_attrs = field_attrs_(&field.attrs)?;
                    let mut adapter = elem_attrs.adapter_attrs_();
                    if is_single && adapter.is_empty_() {
                        adapter = variant_adapter.clone();
                    }
                    let analyzed =
                        analyze_adapter_field_(&mut adapter, &field.ty, scope, position)?;
                    if analyzed.optional && adapter.is_empty_() {
                        return Err(Error::new_spanned(
                            &field.ty,
                            "denco derive 暂不支持 Option<...> 作为 enum payload 元素",
                        ));
                    }
                    // P3-5c/c2：newtype/tuple payload 元素放开「借用 leaf」
                    // （`&'a str` / `&'a [u8]`）与「借用切片（leaf 元素）」
                    // （`N(&'a [u32])`）；用户类型元素借用切片（`&'a [Inner]`）
                    // 与借用容器仍留后续阶段。带适配器时不展开 wire，跳过检查。
                    if adapter.is_empty_()
                        && analyzed.node.is_borrowed_()
                        && analyzed.node.borrowed_leaf_().is_none()
                        && analyzed.node.slice_parts_().is_none()
                    {
                        return Err(Error::new_spanned(
                            &field.ty,
                            "denco derive 暂不支持 enum payload 的借用容器（`Vec<&'a str>` 等 payload 留后续阶段；`&'a str` / `&'a [T]` payload 已支持）",
                        ));
                    }
                    analyzed_elements.push((field.ty.clone(), analyzed, adapter));
                }
                match analyzed_elements.len() {
                    0usize => {
                        return Err(Error::new_spanned(
                            variant,
                            "denco derive 不支持零字段 tuple variant",
                        ));
                    }
                    1usize => {
                        let (ty, analyzed, adapter) = analyzed_elements.remove(0usize);
                        VariantShape::Newtype(payload_element_(ty, analyzed, adapter))
                    }
                    _ => VariantShape::Tuple(
                        analyzed_elements
                            .into_iter()
                            .map(|(ty, analyzed, adapter)| payload_element_(ty, analyzed, adapter))
                            .collect(),
                    ),
                }
            }
            Fields::Named(named) => {
                if !variant_adapter.is_empty_() {
                    return Err(Error::new_spanned(
                        variant,
                        "适配器属性应写在 struct variant 的具体字段上，而不是 variant 上",
                    ));
                }
                let schema = struct_schema_(
                    &Fields::Named(named.clone()),
                    width,
                    owner,
                    scope,
                    ElemPosition::EnumStructField,
                )?;
                // P3-5c/c2：struct variant 字段放开「借用 leaf」与「借用切片
                // （leaf / 用户类型元素）」（`V { nums: &'a [u32] }`、
                // `Option<&'a [u32]>`、`V { items: &'a [Inner] }`）；借用容器
                // （`Vec<&'a str>` 等）仍留后续阶段。
                for field in &schema.fields {
                    if field.presence != Presence::Skipped
                        && field.node.is_borrowed_()
                        && field.node.borrowed_leaf_().is_none()
                        && field.node.slice_parts_().is_none()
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

/// 判断一个 trait bound 是否为 allocator 类约束（按路径最后一段识别）。
///
/// 识别 `Allocator` 与 `AllocatorClone`：
///
/// - `Allocator` / `core::alloc::Allocator` 是既有 allocator 约束；
/// - `AllocatorClone`（`AllocatorClone: Allocator + Clone`）是 nightly
///   `BTreeMap<K, V, A>` / `BTreeSet<T, A>` 等 allocator-aware 容器的约束；
///   不识别它会把类型参数误判成具体 allocator（生成 `<A as Default>::default()`
///   并报 `A: Default`）。
fn is_allocator_bound_(bound: &zyn::syn::TypeParamBound) -> bool {
    let zyn::syn::TypeParamBound::Trait(bound) = bound else {
        return false;
    };
    matches!(
        bound.path.segments.last(),
        Some(segment) if segment.ident == "Allocator" || segment.ident == "AllocatorClone"
    )
}

/// 判断一个泛型类型参数的声明约束里是否出现 `Allocator`。
fn has_allocator_bound_(param: &zyn::syn::TypeParam) -> bool {
    param.bounds.iter().any(is_allocator_bound_)
}

/// 取裸类型路径的 ident（`A` / `N`）；带限定、多段路径或有泛型实参时返回
/// `None`。
fn bare_type_ident_(ty: &Type) -> Option<&Ident> {
    let Type::Path(path) = ty else {
        return None;
    };
    if path.qself.is_some() || path.path.segments.len() != 1usize {
        return None;
    }
    Some(&path.path.segments[0].ident)
}

/// 解析 allocator 类类型参数：声明约束或 `where` 子句里带 `Allocator` 的
/// 类型参数（按声明顺序去重）。
///
/// A（#17）起 allocator 约束可以写在 `where` 子句里（`struct Foo<A> where
/// A: Allocator`），因此不能只看参数声明上的 bounds。
fn allocator_param_idents_(generics: &zyn::syn::Generics) -> Vec<Ident> {
    let mut out: Vec<Ident> = Vec::new();
    for param in &generics.params {
        if let zyn::syn::GenericParam::Type(type_param) = param
            && has_allocator_bound_(type_param)
        {
            out.push(type_param.ident.clone());
        }
    }
    if let Some(where_clause) = &generics.where_clause {
        for predicate in &where_clause.predicates {
            let zyn::syn::WherePredicate::Type(predicate) = predicate else {
                continue;
            };
            let Some(ident) = bare_type_ident_(&predicate.bounded_ty) else {
                continue;
            };
            let declared = generics.params.iter().any(|param| {
                matches!(
                    param,
                    zyn::syn::GenericParam::Type(type_param) if type_param.ident == *ident
                )
            });
            if declared
                && predicate.bounds.iter().any(is_allocator_bound_)
                && !out.iter().any(|existing| existing == ident)
            {
                out.push(ident.clone());
            }
        }
    }
    out
}

/// 尝试把 enum 扫描成 untagged 表示。
///
/// `Ok` 表示 eligible；`Err(reason)` 表示不满足条件（由调用方决定退回 tagged
/// 还是报编译错误）。这里只做静态判定，不生成代码。
fn untagged_schema_(
    variants: &zyn::syn::punctuated::Punctuated<zyn::syn::Variant, zyn::syn::Token![,]>,
    scope: &GenericScope<'_>,
) -> core::result::Result<UntaggedSchema, String> {
    if variants.is_empty() {
        return Err("空 enum 没有可解码的 variant".to_owned());
    }
    let mut out = Vec::with_capacity(variants.len());
    let mut seen = 0u32;
    for variant in variants {
        let attrs = field_attrs_(&variant.attrs).map_err(|error| error.to_string())?;
        if attrs.tag.is_some() {
            return Err(format!(
                "variant `{}` 显式声明了 tag；untagged 模式不接受 variant tag",
                variant.ident
            ));
        }
        let (payload, kind) = match &variant.fields {
            Fields::Unit => (None, LeafKind::Unit),
            Fields::Unnamed(fields) if fields.unnamed.len() == 1usize => {
                let Some(field) = fields.unnamed.first() else {
                    return Err(format!("variant `{}` 缺少 payload", variant.ident));
                };
                let elem_attrs = field_attrs_(&field.attrs).map_err(|error| error.to_string())?;
                if !elem_attrs.adapter_attrs_().is_empty_()
                    || !field_attrs_(&variant.attrs)
                        .map(|attrs| attrs.adapter_attrs_().is_empty_())
                        .unwrap_or(false)
                {
                    return Err(format!(
                        "variant `{}` 的 payload 带适配器；untagged 模式无法在编译期确定叶子 kind",
                        variant.ident
                    ));
                }
                let analyzed = analyze_node_(&field.ty, scope, ElemPosition::EnumNewtypePayload)
                    .map_err(|error| error.to_string())?;
                if analyzed.optional {
                    return Err(format!(
                        "variant `{}` 的 payload 是 Option；untagged 不支持三态",
                        variant.ident
                    ));
                }
                if analyzed.node.contains_borrow_() {
                    return Err(format!(
                        "variant `{}` 的 payload 是借用类型；untagged v1 只支持 owned 叶子",
                        variant.ident
                    ));
                }
                let kind = match &analyzed.node.wire_ {
                    Wire::Leaf(kind) => *kind,
                    Wire::Bytes { mutable: false } => LeafKind::Bytes,
                    Wire::Delegate => {
                        return Err(format!(
                            "variant `{}` 的 payload 是泛型委托；untagged 不支持",
                            variant.ident
                        ));
                    }
                    _ => {
                        return Err(format!(
                            "variant `{}` 的 payload 不是叶子值；untagged 只支持标量 / String / Vec<u8> / Unit",
                            variant.ident
                        ));
                    }
                };
                let allocator = analyzed.node.site_.alloc_.clone();
                (
                    Some(UntaggedPayload {
                        kind,
                        ty: field.ty.clone(),
                        allocator,
                    }),
                    kind,
                )
            }
            Fields::Unnamed(_) => {
                return Err(format!(
                    "variant `{}` 是 tuple variant；untagged 只支持 unit / single newtype",
                    variant.ident
                ));
            }
            Fields::Named(_) => {
                return Err(format!(
                    "variant `{}` 是 struct variant；untagged 只支持 unit / single newtype",
                    variant.ident
                ));
            }
        };
        let bit = kind.mask_bit_();
        if seen & bit != 0u32 {
            return Err(format!(
                "多个 variant 映射到同一个 TokenKind（{kind:?}）；untagged 无法区分"
            ));
        }
        seen |= bit;
        out.push(UntaggedVariant {
            ident: variant.ident.clone(),
            payload,
        });
    }
    // 非整数族必须 wire-disjoint；整数族允许重叠，由 token 层按值收敛。
    for (group, name) in [
        (
            LeafKind::String.mask_bit_() | LeafKind::Char.mask_bit_(),
            "String|Char",
        ),
        (
            LeafKind::Bytes.mask_bit_() | LeafKind::U128.mask_bit_() | LeafKind::I128.mask_bit_(),
            "Bytes|U128|I128",
        ),
        (
            LeafKind::F32.mask_bit_() | LeafKind::F64.mask_bit_(),
            "F32|F64",
        ),
    ] {
        if (seen & group).count_ones() > 1u32 {
            return Err(format!(
                "{name} 在 wire 上无法区分；untagged 需要非整数族 wire-disjoint"
            ));
        }
    }
    Ok(UntaggedSchema { variants: out })
}

/// 解析 `derive` 输入。
///
/// A（#17）起接受任意泛型参数与 `where` 子句：泛型参数全部保存并转发到
/// 生成物；allocator 约束可以写在参数声明或 `where` 子句里。普通类型参数与
/// const 参数不能参与 wire，使用位置由 [`analyze_node_`] 报错。
pub(crate) fn parse_schema_(input: &DeriveInput) -> Result<TypeSchema> {
    let where_clause = input.generics.where_clause.clone();
    let allocator_params = allocator_param_idents_(&input.generics);
    let mut generics: Vec<GenericEntry> = Vec::new();
    let mut type_params: Vec<Ident> = Vec::new();
    let mut const_params: Vec<Ident> = Vec::new();
    for param in &input.generics.params {
        match param {
            zyn::syn::GenericParam::Lifetime(lifetime) => {
                generics.push(GenericEntry::Lifetime(lifetime.clone()));
            }
            zyn::syn::GenericParam::Type(type_param) => {
                let allocator = allocator_params
                    .iter()
                    .any(|ident| ident == &type_param.ident);
                type_params.push(type_param.ident.clone());
                generics.push(GenericEntry::Type {
                    param: type_param.clone(),
                    allocator,
                });
            }
            zyn::syn::GenericParam::Const(const_param) => {
                const_params.push(const_param.ident.clone());
                generics.push(GenericEntry::Const(const_param.clone()));
            }
        }
    }
    let scope = GenericScope {
        type_params_: &type_params,
        const_params_: &const_params,
        allocator_params_: &allocator_params,
    };
    let attrs = type_attrs_(&input.attrs)?;
    if !matches!(&input.data, Data::Enum(_)) && attrs.untagged != UntaggedMode::Auto {
        return Err(Error::new_spanned(
            &input.ident,
            "#[denco(tagged)] / #[denco(untagged)] 只适用于 enum",
        ));
    }
    let mut untagged = None;
    let shape = match &input.data {
        Data::Struct(data) => TypeShape::Struct(struct_schema_(
            &data.fields,
            attrs.tag_width,
            &input.ident,
            &scope,
            ElemPosition::Field,
        )?),
        Data::Enum(data) => {
            let enum_schema = enum_schema_(&data.variants, attrs.tag_width, &input.ident, &scope)?;
            // 显式 variant tag / rename / alias / 显式 tag_width 表达的是 tagged
            // 意图；auto 下直接退回 tagged，显式 untagged 时则是冲突。
            let variant_tagged_intent = data.variants.iter().any(|variant| {
                field_attrs_(&variant.attrs)
                    .map(|attrs| {
                        attrs.tag.is_some() || attrs.rename.is_some() || !attrs.aliases.is_empty()
                    })
                    .unwrap_or(true)
            });
            let forced_tagged = attrs.untagged == UntaggedMode::Tagged
                || (attrs.untagged == UntaggedMode::Auto
                    && (attrs.tag_width_explicit || variant_tagged_intent));
            if forced_tagged {
                if attrs.untagged == UntaggedMode::Untagged {
                    let reason = if attrs.tag_width_explicit {
                        "显式 tag_width 与 untagged 模式冲突"
                    } else {
                        "variant 的 tag / rename / alias 与 untagged 模式冲突"
                    };
                    return Err(Error::new_spanned(&input.ident, reason));
                }
            } else {
                match untagged_schema_(&data.variants, &scope) {
                    Ok(candidate) => untagged = Some(candidate),
                    Err(reason) => {
                        if attrs.untagged == UntaggedMode::Untagged {
                            return Err(Error::new_spanned(
                                &input.ident,
                                format!("#[denco(untagged)] 不可用：{reason}"),
                            ));
                        }
                    }
                }
            }
            TypeShape::Enum(enum_schema)
        }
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
    let mut encode_adapter_ = attrs.encode_as_.clone().or_else(|| attrs.as_.clone());
    let mut decode_adapter_ = attrs.decode_as_.clone().or_else(|| attrs.as_.clone());
    // 类型级 `_` / `Same` 表示走自身 codec：不生成转发 impl，直接使用自身 schema
    // （否则 `Same` 会转发回自身 `TrEncode` / `TrDecode` 造成递归）。
    if encode_adapter_.as_ref().is_some_and(is_same_adapter_) {
        encode_adapter_ = None;
    }
    if decode_adapter_.as_ref().is_some_and(is_same_adapter_) {
        decode_adapter_ = None;
    }
    Ok(TypeSchema {
        ident: input.ident.clone(),
        generics,
        where_clause,
        tag_width: attrs.tag_width,
        decoder_name,
        encoder_name,
        shape,
        untagged,
        encode_adapter_,
        decode_adapter_,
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
