//! derive 解码侧代码生成：为每个用户类型生成私有 parser 状态机与
//! `denco_decoder` 入口。
//!
//! 生成物形状（方案 A，见 `dev-notes/2026-12-05-derive-user-entry.md`）：
//!
//! - 私有 `__DencoDecode{Type}` 实现 `TrMessageDecoder<Output = {Type}>`；
//! - 用户类型上生成 inherent
//!   `pub fn denco_decoder(&MessageConfig) -> impl TrMessageDecoder<Output = Self>`；
//! - 恰有 1 个 allocator 类型参数的类型额外生成公开
//!   `pub fn denco_decoder_in(alloc, &MessageConfig)`（P3-2：arena-owned 容器；
//!   `A: Allocator + Clone`，不要求 `Default`）与隐藏的 provider 入口
//!   `__denco_decoder_in_`。
//!
//! 已落地阶段 D-①（具名 struct 的 leaf / leaf 序列 / leaf Option 字段）、
//! D-②（enum 的 unit / newtype / tuple / struct 四种 variant）与 D-③（嵌套
//! 用户类型的静态子机组合）。

use zyn::{
    proc_macro2::{Ident, TokenStream as TokenStream2},
    quote::{format_ident, quote},
    syn::{Error, Result, Type},
};

use crate::schema_::{
    self, AllocContext, AllocatorKind, BorrowedLeaf, EnumSchema, FieldSchema, LeafKind, Presence,
    StructSchema, TypeSchema, TypeShape, VariantShape, WireShape, borrowed_leaf_from_wire_,
};

/// 生成解码侧代码（trait impl + inherent 入口）。
pub(crate) fn expand_decode_(schema: &TypeSchema) -> Result<TokenStream2> {
    // 借用输出（`&'a str` / `&'a [u8]` / `&'a [T]` / `&'a mut [T]`）需要 arena：
    // 恰好 1 个 allocator 类型参数就是 arena handle（`A = &'a Arena`），`A: 'l`
    // 约束把 arena 生命周期与输出借用的生命周期绑死。0 / ≥2 个参数无法表达。
    // 该约束只放在解码侧：只 derive `Encode` 的借用类型（P2 已有用法）不需要
    // allocator 参数。
    if schema.has_borrowed_() && schema.allocator_params_().len() != 1usize {
        return Err(Error::new_spanned(
            &schema.ident,
            "含借用输出字段（&'a str / &'a [u8] / &'a [T] / &'a mut [T]）的类型必须恰好声明 1 个 allocator 类型参数作为 arena（如 `Foo<'a, A: Allocator>`）；旧入口还要求 `A: Default`，arena 场景请用 `denco_decoder_in`",
        ));
    }
    match &schema.shape {
        TypeShape::Struct(struct_schema) => expand_struct_decode_(schema, struct_schema),
        TypeShape::Enum(enum_schema) => expand_enum_decode_(schema, enum_schema),
    }
}

/// 解码入口生成物：旧公开入口方法、隐藏 provider 入口方法与 trait impl 约束。
struct DecodeEntryTokens {
    /// 旧入口方法的 `where` 子句（`A: Default` + 保守生命周期约束）。
    old_where: TokenStream2,
    /// 旧入口方法体。
    old_body: TokenStream2,
    /// 公开新入口 `denco_decoder_in` 的 tokens（仅「恰 1 个 allocator 参数」时
    /// 生成；0 / ≥2 个参数时为空）。
    public_in_entry: TokenStream2,
    /// 隐藏入口方法 tokens（0 个 allocator 参数时为空）。
    hidden_entry: TokenStream2,
    /// trait impl 的 `where` 子句（保守生命周期约束）。
    trait_impl_where: TokenStream2,
}

/// 生成解码入口与约束（struct / enum 共用）。
///
/// - 旧入口 `denco_decoder(config)`：签名与**有效约束**不变（内部用
///   [`DefaultProvider`]）；inherent impl 已放宽为 `A: Allocator`，`A: Default`
///   下放到本方法的 `where`；
/// - 新入口 `denco_decoder_in(alloc, config)`（P3-2，additive）：仅「恰有 1 个
///   allocator 类型参数」的类型生成；`A: Allocator + Clone`（不要求 `Default`），
///   有生命周期参数时追加 `A: 'l`；内部用 [`ValueProvider`] 调隐藏入口。0 个参数
///   的类型没有可接管的 allocator；≥2 个参数的类型无法用一个 arena handle 表达，
///   均不生成（边界见生成方法的文档注释）；
/// - 隐藏入口 `__denco_decoder_in_(provider, config)`：每个 allocator 参数一个
///   `P: AllocProvider<A> + Clone` 泛型，供跨 crate 子机组合与公开新入口使用；
///   0 个 allocator 参数的类型不生成它。
///
/// [`DefaultProvider`]: ::abs_denco::message::__alloc::DefaultProvider
/// [`ValueProvider`]: ::abs_denco::message::__alloc::ValueProvider
fn build_decode_entry_tokens_(
    schema: &TypeSchema,
    decoder_ident: &Ident,
    all_child_ctor_args: &[TokenStream2],
    extra_bounds: &[TokenStream2],
) -> DecodeEntryTokens {
    let provider_allocators: Vec<&Ident> = schema.allocator_params_();
    let provider_generic_idents: Vec<Ident> = schema.decode_provider_args_();
    let provider_param_idents: Vec<Ident> = (0usize..provider_allocators.len())
        .map(schema_::provider_param_ident_)
        .collect();
    // 保守的 allocator 生命周期约束 + 调用方追加的额外约束（如 P3-5a 借用切片
    // 元素的 `T: 'l`）。二者都进入 trait impl 与三个入口的 where 子句。
    let mut outlives_bounds = schema.allocator_outlives_bounds_();
    outlives_bounds.extend(extra_bounds.iter().cloned());
    let trait_impl_where = if outlives_bounds.is_empty() {
        quote! {}
    } else {
        quote! { where #(#outlives_bounds),* }
    };
    if provider_allocators.is_empty() {
        return DecodeEntryTokens {
            old_where: trait_impl_where.clone(),
            old_body: quote! {
                #decoder_ident::new_(*config, #(#all_child_ctor_args),*)
            },
            public_in_entry: quote! {},
            hidden_entry: quote! {},
            trait_impl_where,
        };
    }
    let mut old_bounds = schema.allocator_default_bounds_();
    old_bounds.extend(outlives_bounds.iter().cloned());
    let old_where = quote! { where #(#old_bounds),* };
    let hidden_where = if outlives_bounds.is_empty() {
        quote! {}
    } else {
        quote! { where #(#outlives_bounds),* }
    };
    let default_providers: Vec<TokenStream2> = provider_allocators
        .iter()
        .map(|_| quote! { ::abs_denco::message::__alloc::DefaultProvider })
        .collect();
    let old_body = quote! {
        Self::__denco_decoder_in_(#(#default_providers,)* config)
    };
    let hidden_generic_params = schema.decode_provider_params_();
    let hidden_params: Vec<TokenStream2> = provider_generic_idents
        .iter()
        .zip(&provider_param_idents)
        .map(|(generic, param)| quote! { #param: #generic })
        .collect();
    let mut hidden_use_args: Vec<TokenStream2> = schema.generic_args_();
    hidden_use_args.extend(
        provider_generic_idents
            .iter()
            .map(|ident| quote! { #ident }),
    );
    let hidden_entry = quote! {
        /// 构造格式无关的解码 parser（显式 allocator 实例；derive 生成物内部使用）。
        #[doc(hidden)]
        #[automatically_derived]
        pub fn __denco_decoder_in_<#(#hidden_generic_params),*>(
            #(#hidden_params,)*
            config: &::abs_denco::message::MessageConfig,
        ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
            + use<#(#hidden_use_args),*>
        #hidden_where
        {
            // 注意求值顺序：子机 ctor 实参会克隆 provider，因此必须先于「把
            // provider 值移动进 `new_` 的形参」求值（形参顺序见 `new_` 定义）。
            #decoder_ident::new_(
                *config,
                #(#all_child_ctor_args,)*
                #(#provider_param_idents,)*
            )
        }
    };
    // P3-2：公开 `denco_decoder_in(alloc, config)`，只在恰有 1 个 allocator 类型
    // 参数时生成。多 allocator 参数的类型无法用「一个 arena handle」表达显式
    // allocator 实例（需要多个 handle 或多个 provider），按 PLAN §2.7 边界不生成。
    let public_in_entry = if provider_allocators.len() == 1usize {
        let allocator = provider_allocators[0usize];
        let decoder_in_name = format_ident!("{}_in", schema.decoder_name);
        let public_in_use_args = schema.generic_args_();
        let mut in_bounds: Vec<TokenStream2> = vec![quote! { #allocator: ::core::clone::Clone }];
        in_bounds.extend(outlives_bounds.iter().cloned());
        let in_where = quote! { where #(#in_bounds),* };
        quote! {
            /// 构造格式无关的解码 parser，所有容器分配进入调用方给出的 allocator。
            ///
            /// 与旧入口 `denco_decoder` 的区别：
            ///
            /// - 旧入口保留兼容语义：要求 allocator 类型参数实现
            ///   `Default`，分配来自 `A::default()`；
            /// - `denco_decoder_in` **不要求** `Default`，只要求
            ///   `A: ::core::alloc::Allocator + ::core::clone::Clone`；典型用法是把
            ///   arena handle（如 `&'a bumpalo::Bump`）作为 `A`，`Vec<T, A>` /
            ///   `Box<[T], A>` / `abs_str::String<A>` 等容器的分配都落进该 arena。
            ///
            /// 能力边界：只有「恰有 1 个 allocator 类型参数」的类型生成该入口。
            /// 0 个 allocator 参数的类型没有可接管的 allocator；≥2 个参数的类型
            /// 无法用一个 handle 表达（需分别显式实例化），两者都请使用旧入口
            /// 或（后续阶段）各自的手工组合。
            ///
            /// 类型声明上的约束会被原样转发：若类型写成
            /// `Foo<A: ::core::alloc::Allocator + ::core::default::Default>`
            /// （P2 的常见写法），新入口同样受 `A: Default` 限制；要使用
            /// `&'a Arena` 这类无 `Default` 的 arena handle，请把类型声明写成
            /// `Foo<A: ::core::alloc::Allocator>`（可另加 `Clone`）。
            ///
            /// 生命周期约束：类型声明了生命周期参数时追加 `A: 'l` 的保守约束
            /// （借用输出 `&'l str` / `&'l [T]` 需要 arena 生命周期覆盖输出引用的
            /// 生命周期；arena handle 如 `&'l Arena` 天然满足）。
            #[automatically_derived]
            pub fn #decoder_in_name(
                alloc: #allocator,
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                + use<#(#public_in_use_args),*>
            #in_where
            {
                Self::__denco_decoder_in_(
                    ::abs_denco::message::__alloc::ValueProvider(alloc),
                    config,
                )
            }
        }
    } else {
        quote! {}
    };
    DecodeEntryTokens {
        old_where,
        old_body,
        public_in_entry,
        hidden_entry,
        trait_impl_where,
    }
}

/// 生成旧入口 `denco_decoder` 的方法文档。
///
/// 含借用输出字段的类型额外提示：旧入口要求 `A: Default`，借用内存经
/// `A::default()` 分配的 arena 永久泄漏，生产环境应改用 `denco_decoder_in`。
fn old_entry_doc_tokens_(schema: &TypeSchema) -> TokenStream2 {
    if schema.has_borrowed_() {
        quote! {
            /// 构造格式无关的解码 parser。
            ///
            /// `config` 为复合层消息策略（顺序/未知/重复/Option 表示）。
            ///
            /// **借用输出提示**：本类型含 `&'a str` / `&'a [T]` 等借用字段；旧入口
            /// 要求 allocator 类型参数实现 `Default`，借用内存经 `A::default()`
            /// 分配的 arena **永久泄漏**。生产环境请改用
            /// `denco_decoder_in(alloc, config)`（arena handle，`A: Allocator +
            /// Clone`）。
        }
    } else {
        quote! {
            /// 构造格式无关的解码 parser。
            ///
            /// `config` 为复合层消息策略（顺序/未知/重复/Option 表示）。
        }
    }
}

/// 生成「单值子机」的构造实参。
///
/// 子类型没有 allocator 实参（`Inner`）时继续走旧入口 `denco_decoder`；有
/// allocator 实参（`Inner<A>`）时走隐藏入口并把父类型对应 provider 的克隆传给
/// 子机（子机 parser 与父 parser 共享同一个 provider 类型）。
fn child_ctor_expr_(user_ty: &Type, alloc_ctx: &AllocContext) -> TokenStream2 {
    let provider_params: Vec<Ident> = alloc_ctx
        .child_provider_indices_(user_ty)
        .into_iter()
        .map(schema_::provider_param_ident_)
        .collect();
    if provider_params.is_empty() {
        return quote! { <#user_ty>::denco_decoder(config) };
    }
    let provider_clones: Vec<TokenStream2> = provider_params
        .iter()
        .map(|param| quote! { #param.clone() })
        .collect();
    quote! {
        <#user_ty>::__denco_decoder_in_(#(#provider_clones,)* config)
    }
}

/// 子机工厂的 provider 形参类型（无捕获工厂 `Fn(&P, &MessageConfig) -> C` 的
/// `P`）。
///
/// - 子类型没有 allocator 实参（`Inner`）→ `()`：工厂不需要 provider；
/// - 1 个 allocator 实参（`Inner<A>`）→ 父 parser 的 provider 泛型 `__P_{i}`；
/// - ≥2 个 allocator 实参 → 按引用元组 `(&__P_i, &__P_j)`，保持无捕获与
///   `Copy`（PLAN D2：provider 作为参数传入，闭包不捕获任何值）。
fn child_factory_provider_ty_(user_ty: &Type, alloc_ctx: &AllocContext) -> TokenStream2 {
    let indices = alloc_ctx.child_provider_indices_(user_ty);
    match indices.as_slice() {
        [] => quote! { () },
        [index] => {
            let provider = schema_::provider_generic_ident_(*index);
            quote! { #provider }
        }
        _ => {
            let providers: Vec<Ident> = indices
                .iter()
                .map(|index| schema_::provider_generic_ident_(*index))
                .collect();
            quote! { (#(&#providers),*) }
        }
    }
}

/// 生成调用子机工厂时传入的 provider 实参表达式（类型是
/// `&[child_factory_provider_ty_]`）。
///
/// 生成在 parser 的 `&mut self` 方法内部，因此用 parser 的 provider 字段
/// （`self.__provider_{i}_`）构造；工厂本身不捕获 provider。
fn child_factory_provider_arg_(user_ty: &Type, alloc_ctx: &AllocContext) -> TokenStream2 {
    let indices = alloc_ctx.child_provider_indices_(user_ty);
    if indices.is_empty() {
        return quote! { &() };
    }
    let fields: Vec<Ident> = indices
        .iter()
        .map(|index| schema_::provider_field_ident_(*index))
        .collect();
    match fields.as_slice() {
        [field] => quote! { &self.#field },
        _ => quote! { &(#(&self.#fields),*) },
    }
}

/// 生成子机工厂泛型参数的声明（无捕获 + `Copy` 契约）。
///
/// 形状：`__F{k}: Fn(&P, &MessageConfig) -> __C{k} + Copy`。`Copy` 是嵌套机器
/// 把工厂值复制给更内层机器的硬约束（probe 实测，E0521 的规避前提）。
fn child_factory_generic_param_(
    factory_generic: &Ident,
    generic: &Ident,
    user_ty: &Type,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    let provider_ty = child_factory_provider_ty_(user_ty, alloc_ctx);
    quote! {
        #factory_generic: ::core::ops::Fn(
            &#provider_ty,
            &::abs_denco::message::MessageConfig,
        ) -> #generic
            + ::core::marker::Copy
    }
}

/// 生成「子机工厂闭包」的构造实参（无捕获的 `Fn(&P, &MessageConfig) -> 子机`）。
///
/// CP1（S2a）起工厂不再捕获 provider：调用方把 `&P` 作为第一个实参传入
/// （见 [`child_factory_provider_arg_`]），闭包只保留 `<#user_ty>` 路径与
/// provider 的克隆，因此是无捕获闭包 ⇒ `Copy`，可被嵌套机器自由复制。
fn child_factory_expr_(user_ty: &Type, alloc_ctx: &AllocContext) -> TokenStream2 {
    let indices = alloc_ctx.child_provider_indices_(user_ty);
    if indices.is_empty() {
        return quote! {
            |_: &(), __config: &::abs_denco::message::MessageConfig| {
                <#user_ty>::denco_decoder(__config)
            }
        };
    }
    if indices.len() == 1usize {
        let provider = schema_::provider_generic_ident_(indices[0usize]);
        return quote! {
            |__provider: &#provider, __config: &::abs_denco::message::MessageConfig| {
                <#user_ty>::__denco_decoder_in_((*__provider).clone(), __config)
            }
        };
    }
    let providers: Vec<Ident> = indices
        .iter()
        .map(|index| schema_::provider_generic_ident_(*index))
        .collect();
    let provider_clones: Vec<TokenStream2> = (0usize..providers.len())
        .map(|index| {
            let literal = zyn::proc_macro2::Literal::usize_unsuffixed(index);
            quote! { __providers.#literal.clone() }
        })
        .collect();
    quote! {
        |__providers: &(#(&#providers),*), __config: &::abs_denco::message::MessageConfig| {
            <#user_ty>::__denco_decoder_in_(#(#provider_clones,)* __config)
        }
    }
}

/// struct 的嵌套子 parser 槽信息。
struct StructChildDec {
    field_index: usize,
    slot_ident: Ident,
    generic_ident: Ident,
    user_ty: Type,
    /// 字段是否为 `Option<用户类型>`（解码时 begin 动作需改写为 `...OrNull`）。
    optional: bool,
    /// 单值包装容器种类（`Box<T>` / `Rc<T>` / `Arc<T>`）；`None` 表示裸用户类型。
    wrapper: Option<crate::schema_::WrapperKind>,
    /// 包装容器的 allocator（`Box<T, A>` 的 `A`）。
    allocator: AllocatorKind,
}

/// 收集 struct 的嵌套用户类型字段（Required / Default / `Option<用户类型>`）。
fn struct_children_decode_(fields: &[FieldSchema]) -> Result<Vec<StructChildDec>> {
    let mut children = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let (wrapper, user_ty) = match field.wire {
            WireShape::UserType => (None, schema_::inner_user_ty_(&field.ty)),
            WireShape::WrappedUser { container } => (
                Some(container),
                crate::schema_::wrapper_inner_ty_(&field.ty),
            ),
            _ => continue,
        };
        let ordinal = children.len();
        children.push(StructChildDec {
            field_index: field.index,
            slot_ident: format_ident!("__child_{}_", ordinal),
            generic_ident: format_ident!("__C{}", ordinal),
            user_ty,
            optional: field.presence == Presence::Optional,
            wrapper,
            allocator: field.allocator.clone(),
        });
    }
    Ok(children)
}

/// struct 的 `Vec<用户类型>` 字段子 parser 槽信息。
struct StructVecChildDec {
    field_index: usize,
    child_slot: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    factory_slot: Ident,
    user_ty: Type,
    /// 字段类型是 `Option<Vec<Inner>>`。
    field_optional: bool,
    /// 元素类型是 `Option<Inner>`。
    elem_optional: bool,
    /// 容器种类（`Vec` / `VecDeque` / `BTreeSet` 等）。
    container: crate::schema_::SeqContainerKind,
    /// 容器 allocator 类型（`Vec<Inner, A>` 的第二个实参）。
    allocator: AllocatorKind,
}

/// 收集 struct 的 `Vec<用户类型>` / `Vec<Option<用户类型>>` 字段。
fn struct_vec_children_decode_(fields: &[FieldSchema]) -> Vec<StructVecChildDec> {
    let mut children = Vec::new();
    for field in fields {
        let WireShape::VecUser {
            container,
            elem_optional,
        } = field.wire
        else {
            continue;
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        let ordinal = children.len();
        children.push(StructVecChildDec {
            field_index: field.index,
            child_slot: format_ident!("__child_vec_{}_", ordinal),
            generic_ident: format_ident!("__CV{}", ordinal),
            factory_generic_ident: format_ident!("__CVF{}", ordinal),
            factory_slot: format_ident!("__child_vec_factory_{}_", ordinal),
            user_ty: schema_::sequence_user_ty_(&field.ty),
            field_optional: field.presence == Presence::Optional,
            elem_optional,
            container,
            allocator: field.allocator.clone(),
        });
    }
    children
}

/// struct 的 `BTreeMap<K, 用户类型>` 字段子 parser 槽信息。
struct StructMapChildDec {
    field_index: usize,
    child_slot: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    factory_slot: Ident,
    user_ty: Type,
}

/// 收集 struct 的自由 map 用户类型 value 字段。
fn struct_map_children_decode_(fields: &[FieldSchema]) -> Vec<StructMapChildDec> {
    let mut children = Vec::new();
    for field in fields {
        if !matches!(field.wire, WireShape::MapUser { .. }) || field.presence == Presence::Skipped {
            continue;
        }
        let ordinal = children.len();
        children.push(StructMapChildDec {
            field_index: field.index,
            child_slot: format_ident!("__child_map_{}_", ordinal),
            generic_ident: format_ident!("__CM{}", ordinal),
            factory_generic_ident: format_ident!("__CMF{}", ordinal),
            factory_slot: format_ident!("__child_map_factory_{}_", ordinal),
            user_ty: map_value_user_ty_(&field.ty),
        });
    }
    children
}

/// 取 `BTreeMap<K, V>` 的 value 用户类型 `V`。
fn map_value_user_ty_(ty: &Type) -> Type {
    // 可选字段的 `field.ty` 是 `Option<map>`，先剥掉外层 `Option`。
    let ty = crate::schema_::strip_option_ty_(ty);
    let Type::Path(path) = ty else {
        return ty.clone();
    };
    let Some(segment) = path.path.segments.last() else {
        return ty.clone();
    };
    let zyn::syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return ty.clone();
    };
    let mut types = args.args.iter().filter_map(|arg| match arg {
        zyn::syn::GenericArgument::Type(inner) => Some(inner),
        _ => None,
    });
    let _key = types.next();
    types.next().cloned().unwrap_or_else(|| ty.clone())
}

/// struct 的 `Vec<map>` / `Vec<Option<map>>` 字段子机槽信息。
struct StructVecMapChildDec {
    field_index: usize,
    /// 外层容器种类。
    container: crate::schema_::SeqContainerKind,
    /// 外层元素位置是否 `Option<map>`。
    elem_optional: bool,
    /// 字段类型是否 `Option<Vec<map>>`。
    field_optional: bool,
    /// 元素 map 的容器种类。
    map: crate::schema_::MapContainerKind,
    /// 元素 map 的 key kind。
    key: LeafKind,
    /// 元素 map 的 value 形态。
    value: crate::schema_::MapElemValue,
    /// 元素 map 的 Rust 类型（累积槽声明用）。
    elem_map_ty: Type,
    /// 当前元素 map 的累积槽。
    map_slot: Ident,
    /// 当前 entry key 槽。
    key_slot: Ident,
    /// 用户类型 value 子机（leaf value 为 `None`）。
    user: Option<StructVecMapUserDec>,
    /// 外层容器 allocator 类型。
    allocator: AllocatorKind,
}

/// `Vec<map>` 字段的用户类型 value 子机槽信息。
struct StructVecMapUserDec {
    child_slot: Ident,
    factory_slot: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    user_ty: Type,
}

/// 收集 struct 的 `Vec<map>` / `Vec<Option<map>>` 字段。
fn struct_vec_map_children_decode_(fields: &[FieldSchema]) -> Vec<StructVecMapChildDec> {
    let mut children = Vec::new();
    for field in fields {
        let WireShape::VecMap {
            container,
            elem_optional,
            map,
            key,
            value,
        } = field.wire
        else {
            continue;
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        let ordinal = children.len();
        // 元素可能是 `Option<map>`：先取序列元素类型，再剥掉元素位置的 Option
        // 得到 map 类型本身（map 槽与子机都按内层 map 类型工作）。
        let elem_ty = crate::schema_::sequence_elem_ty_(&field.ty);
        let elem_map_ty = crate::schema_::strip_option_ty_(&elem_ty).clone();
        let user = match value {
            crate::schema_::MapElemValue::User => Some(StructVecMapUserDec {
                child_slot: format_ident!("__child_vec_map_{}_", ordinal),
                factory_slot: format_ident!("__child_vec_map_factory_{}_", ordinal),
                generic_ident: format_ident!("__CVM{}", ordinal),
                factory_generic_ident: format_ident!("__CVMF{}", ordinal),
                user_ty: crate::schema_::map_value_ty_(&elem_map_ty),
            }),
            crate::schema_::MapElemValue::Leaf(_) => None,
        };
        children.push(StructVecMapChildDec {
            field_index: field.index,
            container,
            elem_optional,
            field_optional: field.presence == Presence::Optional,
            map,
            key,
            value,
            elem_map_ty,
            map_slot: format_ident!("__vec_map_{}_", field.index),
            key_slot: format_ident!("__vec_map_key_{}_", field.index),
            user,
            allocator: field.allocator.clone(),
        });
    }
    children
}

/// 嵌套内联序列内层用户类型元素的子 parser 槽信息。
struct StructNestedUserDec {
    slot: Ident,
    factory_slot: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    /// 子机是否已经收到过首个事件（用于区分「内层序列结束」与子机自身的容器
    /// 结束事件，例如内层是 enum 时子机自己也要收 `SeqEnd`）。
    active_slot: Ident,
    user_ty: Type,
}

/// struct 的借用切片字段（`&'a [T]` / `&'a mut [T]`，元素为 leaf）解码信息。
///
/// 解码增量累积到 `Vec<T, A>`，`SeqEnd` 时 `into_boxed_slice()` → `Box::leak`
/// 得到 `&'a [T]` / `&'a mut [T]`（arena 语义，全部安全代码）。
struct BorrowedSliceDec {
    /// 字段下标。
    field_index: usize,
    /// 累积缓冲槽（`Vec<T, A>`）。
    accum: Ident,
    /// 元素声明类型 `T`（来自 `&'a [T]` 的切片元素）。
    elem_ty: Type,
    /// 元素 kind。
    kind: LeafKind,
    /// 字段是否为 `&'a mut [T]`。
    mutable: bool,
    /// 字段是否为 `Option<&'a [T]>` / `Option<&'a mut [T]>`。
    optional: bool,
}

/// 收集 struct 的借用切片字段。
fn struct_borrowed_slices_decode_(fields: &[FieldSchema]) -> Vec<BorrowedSliceDec> {
    let mut out = Vec::new();
    for field in fields {
        let WireShape::BorrowedSliceLeaf { kind, mutable } = field.wire else {
            continue;
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        out.push(BorrowedSliceDec {
            field_index: field.index,
            accum: format_ident!("__borrowed_{}_", field.index),
            elem_ty: crate::schema_::borrowed_slice_elem_ty_(&field.ty),
            kind,
            mutable,
            optional: field.presence == Presence::Optional,
        });
    }
    out
}

/// struct 的借用切片字段（`&'a [Inner]` / `&'a mut [Inner]`，元素为已派生
/// 用户类型）解码信息。
///
/// 复用 `Vec<Inner, A>` 子机：累积到 `Vec<Inner, A>`，`SeqEnd` 后
/// `into_boxed_slice() → Box::leak` 得到 `&'a [Inner]` / `&'a mut [Inner]`
/// （arena 语义，全部安全代码）。状态机复用 `SeqUser` / `SeqUserAwaitNext`
/// （与 `Vec<Inner>` 字段共用状态变体，push 目标与 SeqEnd 收尾不同）。
struct BorrowedUserSliceDec {
    /// 字段下标。
    field_index: usize,
    /// 累积缓冲槽（`Vec<Inner, A>`）。
    accum: Ident,
    /// 元素用户类型 `Inner`（来自 `&'a [Inner]` 的切片元素；已剥外层 Option）。
    elem_ty: Type,
    /// 子机槽。
    child_slot: Ident,
    /// 子机泛型参数（`__BU{ordinal}`）。
    child_generic: Ident,
    /// 子机工厂槽。
    factory_slot: Ident,
    /// 子机工厂泛型参数（`__BUF{ordinal}`）。
    factory_generic: Ident,
    /// 字段是否为 `&'a mut [Inner]`。
    mutable: bool,
    /// 字段是否为 `Option<&'a [Inner]>`。
    optional: bool,
}

/// 收集 struct 的借用切片字段（元素为用户类型）。
fn struct_borrowed_user_slices_decode_(fields: &[FieldSchema]) -> Vec<BorrowedUserSliceDec> {
    let mut out = Vec::new();
    for field in fields {
        let WireShape::SliceUser { mutable } = field.wire else {
            continue;
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        let ordinal = out.len();
        out.push(BorrowedUserSliceDec {
            field_index: field.index,
            accum: format_ident!("__borrowed_user_{}_", field.index),
            elem_ty: crate::schema_::borrowed_slice_elem_ty_(&field.ty),
            child_slot: format_ident!("__child_bu_{}_", ordinal),
            child_generic: format_ident!("__BU{}", ordinal),
            factory_slot: format_ident!("__child_bu_factory_{}_", ordinal),
            factory_generic: format_ident!("__BUF{}", ordinal),
            mutable,
            optional: field.presence == Presence::Optional,
        });
    }
    out
}

/// struct 的嵌套内联序列字段（`Vec<Vec<T>>` / `Vec<Option<Vec<T>>>` 等，内层
/// 容器与内层元素 `Option` 均已参数化）解码信息。
struct StructNestedChildDec {
    field_index: usize,
    /// 外层容器种类。
    container: crate::schema_::SeqContainerKind,
    /// 字段是否为 `Option<Vec<Vec<T>>>`（字段位置容器 Option）。
    field_optional: bool,
    /// 外层元素是否 `Option<内层序列>`（元素位置显式 null）。
    elem_optional: bool,
    /// 内层容器种类（`Vec` / `VecDeque` / `LinkedList` / 集合等）。
    inner_container: crate::schema_::SeqContainerKind,
    /// 内层元素是否 `Option<...>`（内层元素位置显式 null）。
    inner_elem_optional: bool,
    /// 内层元素形态。
    inner: crate::schema_::NestedInnerElem,
    /// 内层元素的 Rust 类型 `T`。
    inner_elem_ty: Type,
    /// 外层容器的 allocator 类型。
    allocator: AllocatorKind,
    /// 内层容器的 allocator 类型（P3-5d：`Vec<Vec<T, A>>` 等的内层显式
    /// allocator；`AllocatorKind::None` 表示 Global）。
    inner_allocator: AllocatorKind,
    /// 内层用户类型元素的子机槽（内层为 leaf 时为 `None`）。
    user: Option<StructNestedUserDec>,
}

/// 收集 struct 的嵌套内联序列字段。
fn struct_nested_children_decode_(fields: &[FieldSchema]) -> Vec<StructNestedChildDec> {
    let mut out = Vec::new();
    for field in fields {
        let WireShape::NestedSeq {
            container,
            elem_optional,
            inner_container,
            inner_elem_optional,
            inner,
        } = field.wire
        else {
            continue;
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        let ordinal = out.len();
        let user = match inner {
            crate::schema_::NestedInnerElem::User => Some(StructNestedUserDec {
                slot: format_ident!("__nested_user_{}_", field.index),
                factory_slot: format_ident!("__nested_user_factory_{}_", field.index),
                generic_ident: format_ident!("__NU{}", ordinal),
                factory_generic_ident: format_ident!("__NUF{}", ordinal),
                active_slot: format_ident!("__nested_user_active_{}_", field.index),
                user_ty: crate::schema_::nested_seq_inner_elem_ty_(&field.ty),
            }),
            crate::schema_::NestedInnerElem::Leaf(_) => None,
        };
        out.push(StructNestedChildDec {
            field_index: field.index,
            container,
            field_optional: field.presence == Presence::Optional,
            elem_optional,
            inner_container,
            inner_elem_optional,
            inner,
            inner_elem_ty: crate::schema_::nested_seq_inner_elem_ty_(&field.ty),
            allocator: field.allocator.clone(),
            inner_allocator: field.inner_allocator.clone().unwrap_or(AllocatorKind::None),
            user,
        });
    }
    out
}

/// struct 的 map 内联序列字段（`BTreeMap<K, Vec<T>>` 等，内层容器与内层元素
/// `Option` 均已参数化）解码信息。
struct StructMapNestedChildDec {
    field_index: usize,
    /// map 容器种类。
    container: crate::schema_::MapContainerKind,
    /// key 的叶子 kind。
    key: LeafKind,
    /// 内层容器种类（`Vec` / `VecDeque` / `LinkedList` / 集合等）。
    inner_container: crate::schema_::SeqContainerKind,
    /// 内层元素是否 `Option<...>`（内层元素位置显式 null）。
    inner_elem_optional: bool,
    /// 内层元素形态。
    inner: crate::schema_::NestedInnerElem,
    /// 内层元素的 Rust 类型 `T`。
    inner_elem_ty: Type,
    /// 内层容器的 allocator 类型（P3-5d：`BTreeMap<K, Vec<T, A>>` 的内层显式
    /// allocator；`AllocatorKind::None` 表示 Global）。
    inner_allocator: AllocatorKind,
    /// 内层用户类型元素的子机槽。
    user: Option<StructNestedUserDec>,
}

/// 收集 struct 的 map 内联序列字段。
fn struct_map_nested_children_decode_(fields: &[FieldSchema]) -> Vec<StructMapNestedChildDec> {
    let mut out = Vec::new();
    for field in fields {
        let WireShape::MapNestedSeq {
            container,
            key,
            inner_container,
            inner_elem_optional,
            inner,
        } = field.wire
        else {
            continue;
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        let ordinal = out.len();
        let user = match inner {
            crate::schema_::NestedInnerElem::User => Some(StructNestedUserDec {
                slot: format_ident!("__map_nested_user_{}_", field.index),
                factory_slot: format_ident!("__map_nested_user_factory_{}_", field.index),
                generic_ident: format_ident!("__MNU{}", ordinal),
                factory_generic_ident: format_ident!("__MNUF{}", ordinal),
                active_slot: format_ident!("__map_nested_user_active_{}_", field.index),
                user_ty: crate::schema_::map_nested_inner_elem_ty_(&field.ty),
            }),
            crate::schema_::NestedInnerElem::Leaf(_) => None,
        };
        out.push(StructMapNestedChildDec {
            field_index: field.index,
            container,
            key,
            inner_container,
            inner_elem_optional,
            inner,
            inner_elem_ty: crate::schema_::map_nested_inner_elem_ty_(&field.ty),
            inner_allocator: field.inner_allocator.clone().unwrap_or(AllocatorKind::None),
            user,
        });
    }
    out
}

/// CP2 batch 1：`Vec<leaf>` / `Vec<Option<leaf>>` 字段的容器子机接线信息。
///
/// 仅在 `wire_::GEN_FLAGS.leaf_seq_` 打开时收集；关闭时为空，字段仍走 S1 的扁平
/// `SeqBegin` / `SeqElem` / `SeqEnd` arm（旧路径可回退）。
struct SeqMachineDec {
    /// 字段下标。
    field_index_: usize,
    /// 字段是否为 `Option<Vec<...>>`（字段位置显式 null 用 `or_null()`）。
    field_optional_: bool,
    /// 机器类型（parser 槽与状态类型）。
    machine_ty_: TokenStream2,
    /// 机器定义 tokens（整批拼进同一模块作用域）。
    definitions_: Vec<TokenStream2>,
    /// 机器构造表达式（可在 parser 的 `&mut self` 方法内使用）。
    ctor_: TokenStream2,
    /// 字段是否是「可选自由 map」：此类字段的 parser 槽直接存内层 map
    /// （`Option<map>`），与 `Option<Option<map>>` 的槽约定不同
    /// （见 `optional_map_slot_`），机器填槽 / null arm 需按此适配。
    map_slot_: bool,
}

/// 各批次形态「父 parser 既有用户子机槽」的收集结果集合。
///
/// 批次 1–5 逐批增加形态后，收集器参数会持续膨胀；集中成一个结构体传入
/// （避免 `clippy::too_many_arguments`，也便于后续批次按需扩展）。
struct SeqMachineChildren<'a> {
    /// `Vec<User>` / 借用用户切片 / `Vec<map>` 内层用户的既有子机槽。
    vec_children_: &'a [StructVecChildDec],
    /// 借用用户切片的既有子机槽。
    borrowed_user_slices_: &'a [BorrowedUserSliceDec],
    /// 内联嵌套序列的内层用户元素子机槽。
    nested_children_: &'a [StructNestedChildDec],
    /// map 内联序列的内层用户元素子机槽。
    map_nested_children_: &'a [StructMapNestedChildDec],
    /// 自由 map 用户类型 value 的既有子机槽。
    map_children_: &'a [StructMapChildDec],
    /// `Vec<map>` 内层用户类型 value 的既有子机槽。
    vec_map_children_: &'a [StructVecMapChildDec],
    /// `[Inner; N]` 的既有用户子机槽（批次 6，`__AUC{n}` / `__AUF{n}`）。
    array_user_children_: &'a [(usize, Ident, Type, usize)],
    /// owned 切片用户类型元素的既有子机槽（批次 6，`__OUC{n}` / `__OUF{n}`）。
    owned_user_children_: &'a [(usize, Ident, Type, AllocatorKind, Type, Type)],
    /// 单值包装用户类型字段的既有子机槽（批次 6，`__C{n}` / `__child_{n}_`）。
    struct_children_: &'a [StructChildDec],
}

/// 生成 `Vec<leaf>` / `Vec<User>` / 借用切片字段的解码容器子机。
///
/// 批次 1 `VecLeaf` 覆盖 `Vec` / `VecDeque` / `LinkedList` / `BinaryHeap` /
/// `BTreeSet` / `HashSet` × `Global` / allocator 参数 / 具体 allocator；
/// `Vec<u8>` 属 Bytes 单值（`WireShape::Leaf(Bytes)`），不在此列。
/// 批次 3 `BorrowedSliceLeaf` / `SliceUser` 覆盖 `&'l [T]` / `&'l mut [T]` /
/// `&'l [Inner]` / `&'l mut [Inner]`（累积后 `Box::leak`）。
fn collect_seq_machines_(
    fields: &[FieldSchema],
    schema: &TypeSchema,
    alloc_ctx: &AllocContext,
    children: &SeqMachineChildren<'_>,
) -> Result<Vec<SeqMachineDec>> {
    let mut ordinal = 0usize;
    let mut machines: Vec<SeqMachineDec> = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        // 批次 1：`Vec<leaf>` / `Vec<Option<leaf>>`（元素是具体叶子子机）。
        // 批次 2：`Vec<User>` / `Vec<Option<User>>`（复用父 parser 的用户子机族）。
        // 批次 3：借用切片（leaf / user 元素，累积后 leak）。
        // 批次 4：内联嵌套序列 / map 内联序列（外层容器机递归组合内层容器机）。
        // 批次 5：自由 map（`MapLeaf` / `MapUser`）与 `Vec<map>`。
        let is_leaf =
            matches!(field.wire, WireShape::VecLeaf { .. }) && crate::wire_::GEN_FLAGS.leaf_seq_;
        let is_user =
            matches!(field.wire, WireShape::VecUser { .. }) && crate::wire_::GEN_FLAGS.user_seq_;
        let is_borrowed_leaf = matches!(field.wire, WireShape::BorrowedSliceLeaf { .. })
            && crate::wire_::GEN_FLAGS.borrowed_slice_;
        let is_borrowed_user = matches!(field.wire, WireShape::SliceUser { .. })
            && crate::wire_::GEN_FLAGS.borrowed_slice_;
        let is_nested =
            matches!(field.wire, WireShape::NestedSeq { .. }) && crate::wire_::GEN_FLAGS.nested_;
        let is_map_nested =
            matches!(field.wire, WireShape::MapNestedSeq { .. }) && crate::wire_::GEN_FLAGS.nested_;
        let is_map = matches!(
            field.wire,
            WireShape::MapLeaf { .. } | WireShape::MapUser { .. }
        ) && crate::wire_::GEN_FLAGS.map_;
        let is_vec_map =
            matches!(field.wire, WireShape::VecMap { .. }) && crate::wire_::GEN_FLAGS.map_;
        // 批次 6：定长数组 / owned 切片 / 单值包装。
        let is_array = matches!(
            field.wire,
            WireShape::ArrayLeaf { .. }
                | WireShape::ArrayUser { .. }
                | WireShape::ArrayBorrowedLeaf { .. }
        ) && crate::wire_::GEN_FLAGS.array_wrapper_;
        let is_owned = (matches!(field.wire, WireShape::OwnedSliceUser { .. })
            || matches!(
                field.wire,
                WireShape::OwnedSlice { kind, .. } if kind != LeafKind::Bytes
            ))
            && crate::wire_::GEN_FLAGS.array_wrapper_;
        // 字段位置 `Option<Box<T>>`（内部是 leaf 形态）的 null 由 token 层发
        // `Value { kind, ValueRef::Null }`，`or_null()` 不覆盖 `NeedValue`，因此
        // 该组合暂继续走旧扁平路径（值为 `Some` 时新旧 wire 一致）。
        let is_wrapped = matches!(
            field.wire,
            WireShape::WrappedLeaf { .. }
                | WireShape::WrappedUser { .. }
                | WireShape::WrappedBorrowedLeaf { .. }
        ) && crate::wire_::GEN_FLAGS.array_wrapper_
            && !(field.presence == Presence::Optional
                && matches!(
                    field.wire,
                    WireShape::WrappedLeaf { .. } | WireShape::WrappedBorrowedLeaf { .. }
                ));
        if !is_leaf
            && !is_user
            && !is_borrowed_leaf
            && !is_borrowed_user
            && !is_nested
            && !is_map_nested
            && !is_map
            && !is_vec_map
            && !is_array
            && !is_owned
            && !is_wrapped
        {
            continue;
        }
        // 解析该字段复用的父 parser 用户子机泛型对与工厂槽（内层用户元素）。
        // `wrapper_child_slot`：`WrappedUser` 的父 parser 用户子机槽。
        let mut wrapper_child_slot: Option<Ident> = None;
        let (pair, factory_slot) = if is_user {
            let child = children
                .vec_children_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    Error::new_spanned(
                        &field.ty,
                        "内部错误：Vec<User> 字段缺少既有用户子机槽信息（CP3 接线不一致）",
                    )
                })?;
            (
                Some((
                    child.generic_ident.clone(),
                    child.factory_generic_ident.clone(),
                )),
                Some(child.factory_slot.clone()),
            )
        } else if is_borrowed_user {
            let child = children
                .borrowed_user_slices_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    Error::new_spanned(
                        &field.ty,
                        "内部错误：借用用户切片字段缺少既有用户子机槽信息（batch 3 接线不一致）",
                    )
                })?;
            (
                Some((child.child_generic.clone(), child.factory_generic.clone())),
                Some(child.factory_slot.clone()),
            )
        } else if is_nested {
            let child = children
                .nested_children_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    Error::new_spanned(
                        &field.ty,
                        "内部错误：嵌套内联序列字段缺少既有用户子机槽信息（batch 4 接线不一致）",
                    )
                })?;
            match child.user.as_ref() {
                Some(user) => (
                    Some((
                        user.generic_ident.clone(),
                        user.factory_generic_ident.clone(),
                    )),
                    Some(user.factory_slot.clone()),
                ),
                None => (None, None),
            }
        } else if is_map_nested {
            let child = children
                .map_nested_children_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    Error::new_spanned(
                        &field.ty,
                        "内部错误：map 内联序列字段缺少既有用户子机槽信息（batch 4 接线不一致）",
                    )
                })?;
            match child.user.as_ref() {
                Some(user) => (
                    Some((
                        user.generic_ident.clone(),
                        user.factory_generic_ident.clone(),
                    )),
                    Some(user.factory_slot.clone()),
                ),
                None => (None, None),
            }
        } else if is_map {
            // `MapUser` 的 value 用户类型子机复用父 parser 的 `__CM{n}` /
            // `__CMF{n}`（batch 5）；`MapLeaf` 没有用户子机。
            match field.wire {
                WireShape::MapUser { .. } => {
                    let child = children.map_children_
                        .iter()
                        .find(|child| child.field_index == field.index)
                        .ok_or_else(|| {
                            Error::new_spanned(
                                &field.ty,
                                "内部错误：MapUser 字段缺少既有用户子机槽信息（batch 5 接线不一致）",
                            )
                        })?;
                    (
                        Some((
                            child.generic_ident.clone(),
                            child.factory_generic_ident.clone(),
                        )),
                        Some(child.factory_slot.clone()),
                    )
                }
                _ => (None, None),
            }
        } else if is_array || is_owned || is_wrapped {
            // 批次 6：数组 / owned 切片的用户类型元素复用父 parser 既有子机泛型对
            // （数组 `__AUC{n}` / `__AUF{n}`、owned 切片 `__OUC{n}` / `__OUF{n}`）。
            if is_array && matches!(field.wire, WireShape::ArrayUser { .. }) {
                let position = children
                    .array_user_children_
                    .iter()
                    .position(|(index, _, _, _)| *index == field.index)
                    .ok_or_else(|| {
                        Error::new_spanned(
                            &field.ty,
                            "内部错误：ArrayUser 字段缺少既有用户子机槽信息（batch 6 接线不一致）",
                        )
                    })?;
                (
                    Some((
                        format_ident!("__AUC{}", position),
                        format_ident!("__AUF{}", position),
                    )),
                    Some(format_ident!("__child_array_user_factory_{}_", position)),
                )
            } else if is_owned && matches!(field.wire, WireShape::OwnedSliceUser { .. }) {
                let position = children
                    .owned_user_children_
                    .iter()
                    .position(|(index, _, _, _, _, _)| *index == field.index)
                    .ok_or_else(|| {
                        Error::new_spanned(
                            &field.ty,
                            "内部错误：OwnedSliceUser 字段缺少既有用户子机槽信息（batch 6 接线不一致）",
                        )
                    })?;
                (
                    Some((
                        format_ident!("__OUC{}", position),
                        format_ident!("__OUF{}", position),
                    )),
                    Some(format_ident!("__child_owned_user_factory_{}_", position)),
                )
            } else if is_wrapped && matches!(field.wire, WireShape::WrappedUser { .. }) {
                // `Box<Inner>`：复用父 parser 既有用户子机槽（`__C{n}` /
                // `__child_{n}_`）；包装机转发其 `start()` / `on_event()`。
                let child = children
                    .struct_children_
                    .iter()
                    .find(|child| child.field_index == field.index)
                    .ok_or_else(|| {
                        Error::new_spanned(
                            &field.ty,
                            "内部错误：WrappedUser 字段缺少既有用户子机槽信息（batch 6 接线不一致）",
                        )
                    })?;
                wrapper_child_slot = Some(child.slot_ident.clone());
                (
                    Some((child.generic_ident.clone(), child.generic_ident.clone())),
                    None,
                )
            } else {
                (None, None)
            }
        } else if is_vec_map {
            // `Vec<map>` 的内层用户类型 value 子机复用父 parser 的 `__CVM{n}` /
            // `__CVMF{n}`（batch 5）；leaf value 没有用户子机。
            let child = children
                .vec_map_children_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    Error::new_spanned(
                        &field.ty,
                        "内部错误：Vec<map> 字段缺少既有用户子机槽信息（batch 5 接线不一致）",
                    )
                })?;
            match child.user.as_ref() {
                Some(user) => (
                    Some((
                        user.generic_ident.clone(),
                        user.factory_generic_ident.clone(),
                    )),
                    Some(user.factory_slot.clone()),
                ),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        let ctx = crate::dec_machine_::DecMachineCtx {
            owner_ident_: &schema.ident,
            tag_width_: schema.tag_width.tokens(),
            alloc_ctx_: alloc_ctx,
            user_pair_names_: pair.as_ref().map(|(child, factory)| (child, factory)),
        };
        let tokens =
            crate::dec_machine_::emit_dec_machines_(&field.node, &field.ty, &mut ordinal, &ctx)?;
        let mut ctor_provider = quote! { () };
        let mut ctor_child_provider = quote! { () };
        let mut ctor_factory = quote! { () };
        if let Some(index) = tokens.provider_index_() {
            let field_ident = schema_::provider_field_ident_(index);
            ctor_provider = quote! { self.#field_ident.clone() };
        }
        if let Some(index) = tokens.child_provider_index_() {
            // 机器字段存 child provider 的**值**（工厂签名是 `Fn(&P, ..)`，
            // 机器内部再借出 `&self.__child_provider_`）。
            let field_ident = schema_::provider_field_ident_(index);
            ctor_child_provider = quote! { self.#field_ident.clone() };
        }
        if let Some(factory_slot) = factory_slot {
            ctor_factory = quote! { self.#factory_slot };
        }
        if let Some(child_slot) = &wrapper_child_slot {
            ctor_factory = quote! { self.#child_slot.take() };
        }
        let ctor = tokens.machine_ctor_expr_(&crate::dec_machine_::DecMachineCtorArgs {
            config_: quote! { self.config_ },
            provider_: ctor_provider,
            child_provider_: ctor_child_provider,
            factory_: ctor_factory,
        });
        machines.push(SeqMachineDec {
            field_index_: field.index,
            field_optional_: field.presence == Presence::Optional,
            map_slot_: optional_map_slot_(field),
            machine_ty_: tokens.machine_ty_tokens_(),
            definitions_: tokens.definitions_().to_vec(),
            ctor_: ctor,
        });
    }
    Ok(machines)
}

/// 生成机器字段在 `Fields + FieldKey` 的分发 arm（构造机器并返回其 `start()`）。
fn build_seq_machine_dispatch_arm_(machine: &SeqMachineDec, state_ident: &Ident) -> TokenStream2 {
    let field_index = machine.field_index_;
    let machine_slot = format_ident!("__machine_{}_", field_index);
    let ctor = &machine.ctor_;
    let start = if machine.field_optional_ {
        quote! {
            {
                let __machine = #ctor;
                let __start = ::abs_denco::message::DecodeAction::or_null(
                    ::abs_denco::message::TrMessageDecoder::start(&__machine),
                );
                self.#machine_slot = ::core::option::Option::Some(__machine);
                __start
            }
        }
    } else {
        quote! {
            {
                let __machine = #ctor;
                let __start =
                    ::abs_denco::message::TrMessageDecoder::start(&__machine);
                self.#machine_slot = ::core::option::Option::Some(__machine);
                __start
            }
        }
    };
    quote! {
        #field_index => {
            let __start = #start;
            self.state_ = #state_ident::MachineSeqStart(#field_index);
            ::core::result::Result::Ok(__start)
        }
    }
}

/// 生成机器字段的「字段位置显式 null」arm（仅 `Option<Vec<...>>` 字段）。
fn build_seq_machine_null_arms_(
    machines: &[SeqMachineDec],
    slot_idents: &[Ident],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    machines
        .iter()
        .filter(|machine| machine.field_optional_)
        .map(|machine| {
            let field_index = machine.field_index_;
            let machine_slot = format_ident!("__machine_{}_", field_index);
            let slot = &slot_idents[field_index];
            let null_value = if machine.map_slot_ {
                quote! { ::core::option::Option::None }
            } else {
                quote! {
                    ::core::option::Option::Some(::core::option::Option::None)
                }
            };
            quote! {
                #field_index => {
                    let _ = self.#machine_slot.take();
                    self.#slot = #null_value;
                    self.state_ = #state_ident::Fields;
                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                }
            }
        })
        .collect()
}

/// 生成机器字段的事件转发 arm：子机 `Done` 后 `finish()` 填槽并回到字段循环。
fn build_seq_machine_event_arms_(
    machines: &[SeqMachineDec],
    slot_idents: &[Ident],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    machines
        .iter()
        .map(|machine| {
            let field_index = machine.field_index_;
            let machine_slot = format_ident!("__machine_{}_", field_index);
            let slot = &slot_idents[field_index];
            let wrap = if machine.field_optional_ && !machine.map_slot_ {
                quote! { ::core::option::Option::Some(::core::option::Option::Some(__output)) }
            } else {
                quote! { ::core::option::Option::Some(__output) }
            };
            quote! {
                #field_index => {
                    let __action = match self.#machine_slot.as_mut() {
                        ::core::option::Option::Some(__machine) => {
                            ::abs_denco::message::TrMessageDecoder::on_event(
                                __machine,
                                __event,
                            )?
                        }
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    if matches!(__action, DecodeAction::Done) {
                        let Some(__machine) = self.#machine_slot.take() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        let __output = match ::abs_denco::message::TrMessageDecoder::finish(
                            __machine,
                        ) {
                            ::core::result::Result::Ok(__output) => __output,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                        self.#slot = #wrap;
                        self.state_ = #state_ident::Fields;
                        return ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd);
                    }
                    self.state_ = #state_ident::MachineSeq(#field_index);
                    ::core::result::Result::Ok(__action)
                }
            }
        })
        .collect()
}

/// 生成 struct 的 parser 状态机与 `denco_decoder` 入口。
fn expand_struct_decode_(
    schema: &TypeSchema,
    struct_schema: &StructSchema,
) -> Result<TokenStream2> {
    let ident = &schema.ident;
    let decoder_ident = format_ident!("__DencoDecode{}", ident);
    let state_ident = format_ident!("__DencoDecode{}State", ident);
    let match_fn_ident = format_ident!("__denco_decode_match_field_{}", ident);
    let tag_width = schema.tag_width.tokens();
    let decoder_name = &schema.decoder_name;
    let self_ty = schema.self_ty_tokens_();
    let user_generic_args = schema.generic_args_();
    let alloc_ctx = AllocContext::new_(schema);
    let provider_allocators: Vec<&Ident> = schema.allocator_params_();
    let provider_generic_idents: Vec<Ident> = schema.decode_provider_args_();
    let provider_field_idents: Vec<Ident> = (0usize..provider_allocators.len())
        .map(schema_::provider_field_ident_)
        .collect();
    let provider_param_idents: Vec<Ident> = (0usize..provider_allocators.len())
        .map(schema_::provider_param_ident_)
        .collect();
    let fields = &struct_schema.fields;
    let field_count = fields.len();
    if field_count > 64usize {
        return Err(Error::new_spanned(
            ident,
            "denco derive 目前最多支持 64 个字段（seen 位图）",
        ));
    }
    let children = struct_children_decode_(fields)?;
    let vec_children = struct_vec_children_decode_(fields);
    let borrowed_slices = struct_borrowed_slices_decode_(fields);
    let borrowed_user_slices = struct_borrowed_user_slices_decode_(fields);
    let nested_children = struct_nested_children_decode_(fields);
    let map_nested_children = struct_map_nested_children_decode_(fields);
    let map_children = struct_map_children_decode_(fields);
    let vec_map_children = struct_vec_map_children_decode_(fields);
    for field in fields {
        // `&mut [T]` 没有 `Default` 值（`&[T]` / `&str` 有），因此
        // `#[denco(default)]` 对可变借用切片无法生成缺省值。
        if matches!(
            field.wire,
            WireShape::BorrowedSliceLeaf { .. } | WireShape::SliceUser { .. }
        ) && field.presence == Presence::Default
            && crate::schema_::borrowed_mutable_(&field.ty)
        {
            return Err(Error::new_spanned(
                &field.ty,
                "`&'a mut [T]` 字段不支持 #[denco(default)]（`&mut [T]` 没有 Default 值；请改为必填字段或 Option<&'a mut [T]>）",
            ));
        }
    }
    let array_children: Vec<(usize, Ident, Type, usize, LeafKind)> = fields
        .iter()
        .filter_map(|field| match field.wire {
            WireShape::ArrayLeaf { kind, len } => {
                let Type::Array(array) = crate::schema_::strip_option_ty_(&field.ty) else {
                    return None;
                };
                let elem_ty = (*array.elem).clone();
                let slot = format_ident!("__array_{}_", field.index);
                Some((field.index, slot, elem_ty, len, kind))
            }
            // P3-5b：数组元素是借用 leaf（`[&'a str; N]` / `[&'a mut [u8]; N]`），
            // 槽类型是 `[Option<&'a str>; N]`，元素值在 value 分支做 arena 拷贝。
            WireShape::ArrayBorrowedLeaf { elem, len } => {
                let Type::Array(array) = crate::schema_::strip_option_ty_(&field.ty) else {
                    return None;
                };
                let elem_ty = (*array.elem).clone();
                let slot = format_ident!("__array_{}_", field.index);
                Some((field.index, slot, elem_ty, len, elem.leaf_kind_()))
            }
            _ => None,
        })
        .collect();
    let array_field_slots: Vec<(usize, Ident, Type, usize, LeafKind)> = array_children;
    // `[Inner; N]`：固定 arity 的用户类型元素数组（每个位置一个子机）。
    let array_user_children: Vec<(usize, Ident, Type, usize)> = fields
        .iter()
        .filter_map(|field| match field.wire {
            WireShape::ArrayUser { len } => {
                let Type::Array(array) = crate::schema_::strip_option_ty_(&field.ty) else {
                    return None;
                };
                let elem_ty = (*array.elem).clone();
                let slot = format_ident!("__array_user_{}_", field.index);
                Some((field.index, slot, elem_ty, len))
            }
            _ => None,
        })
        .collect();
    // owned 切片容器 + 用户类型元素：先累积到 `Vec<Inner, A>`，SeqEnd 转入容器。
    let owned_user_children: Vec<(usize, Ident, Type, AllocatorKind, Type, Type)> = fields
        .iter()
        .filter_map(|field| match field.wire {
            WireShape::OwnedSliceUser { .. } => {
                let (elem_ty, _allocator) = crate::schema_::owned_slice_parts_(&field.ty)?;
                let alloc_kind = field.allocator.clone();
                let accum = format_ident!("__owned_user_{}_", field.index);
                Some((
                    field.index,
                    accum,
                    elem_ty.clone(),
                    alloc_kind,
                    crate::schema_::strip_option_ty_(&field.ty).clone(),
                    elem_ty,
                ))
            }
            _ => None,
        })
        .collect();
    let owned_children: Vec<(
        usize,
        Ident,
        Type,
        AllocatorKind,
        TokenStream2,
        LeafKind,
        Type,
    )> = fields
        .iter()
        .filter_map(|field| match field.wire {
            WireShape::OwnedSlice { kind, .. } => {
                let (elem_ty, _allocator) = crate::schema_::owned_slice_parts_(&field.ty)?;
                let aux = format_ident!("__owned_{}_", field.index);
                let alloc_kind = field.allocator.clone();
                Some((
                    field.index,
                    aux,
                    elem_ty,
                    alloc_kind,
                    kind.token_kind(),
                    kind,
                    crate::schema_::strip_option_ty_(&field.ty).clone(),
                ))
            }
            _ => None,
        })
        .collect();
    // 批次 1–6：`Vec<leaf>` / `Vec<User>` / 借用切片 / 内联嵌套序列 /
    // map 内联序列 / 自由 map / `Vec<map>` / 定长数组 / owned 切片 / 单值包装
    // 走可组合容器子机；旧扁平 arm 保留在对应 flag 关闭分支。
    let machine_children = SeqMachineChildren {
        vec_children_: &vec_children,
        borrowed_user_slices_: &borrowed_user_slices,
        nested_children_: &nested_children,
        map_nested_children_: &map_nested_children,
        map_children_: &map_children,
        vec_map_children_: &vec_map_children,
        array_user_children_: &array_user_children,
        owned_user_children_: &owned_user_children,
        struct_children_: &children,
    };
    let seq_machines = collect_seq_machines_(fields, schema, &alloc_ctx, &machine_children)?;
    let seq_machine_definitions: Vec<TokenStream2> = seq_machines
        .iter()
        .flat_map(|machine| machine.definitions_.iter().cloned())
        .collect();
    let seq_machine_slot_decls: Vec<TokenStream2> = seq_machines
        .iter()
        .map(|machine| {
            let slot = format_ident!("__machine_{}_", machine.field_index_);
            let ty = &machine.machine_ty_;
            quote! { #slot: ::core::option::Option<#ty>, }
        })
        .collect();
    let seq_machine_slot_inits: Vec<TokenStream2> = seq_machines
        .iter()
        .map(|machine| {
            let slot = format_ident!("__machine_{}_", machine.field_index_);
            quote! { #slot: ::core::option::Option::None, }
        })
        .collect();
    let generic_params: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let generic = &child.generic_ident;
            let user_ty = &child.user_ty;
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #user_ty>
            }
        })
        .collect();
    let generic_idents: Vec<&Ident> = children.iter().map(|child| &child.generic_ident).collect();
    let child_params: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            let generic = &child.generic_ident;
            quote! { #slot: #generic }
        })
        .collect();
    let child_decls: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            let generic = &child.generic_ident;
            quote! { #slot: ::core::option::Option<#generic>, }
        })
        .collect();
    let child_inits: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            quote! { #slot: ::core::option::Option::Some(#slot), }
        })
        .collect();
    let child_ctor_args: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let user_ty = &child.user_ty;
            child_ctor_expr_(user_ty, &alloc_ctx)
        })
        .collect();
    let vec_generic_params: Vec<TokenStream2> = vec_children
        .iter()
        .map(|child| {
            let generic = &child.generic_ident;
            let user_ty = &child.user_ty;
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #user_ty>
            }
        })
        .collect();
    let vec_factory_generic_params: Vec<TokenStream2> = vec_children
        .iter()
        .map(|child| {
            child_factory_generic_param_(
                &child.factory_generic_ident,
                &child.generic_ident,
                &child.user_ty,
                &alloc_ctx,
            )
        })
        .collect();
    let vec_generic_idents: Vec<&Ident> = vec_children
        .iter()
        .map(|child| &child.generic_ident)
        .collect();
    let vec_factory_generic_idents: Vec<&Ident> = vec_children
        .iter()
        .map(|child| &child.factory_generic_ident)
        .collect();
    let vec_child_decls: Vec<TokenStream2> = vec_children
        .iter()
        .map(|child| {
            let slot = &child.child_slot;
            let generic = &child.generic_ident;
            let factory_slot = &child.factory_slot;
            let factory_generic = &child.factory_generic_ident;
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
            }
        })
        .collect();
    let vec_child_params: Vec<TokenStream2> = vec_children
        .iter()
        .map(|child| {
            let factory_slot = &child.factory_slot;
            let factory_generic = &child.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let vec_child_inits: Vec<TokenStream2> = vec_children
        .iter()
        .map(|child| {
            let slot = &child.child_slot;
            let factory_slot = &child.factory_slot;
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
            }
        })
        .collect();
    let vec_child_ctor_args: Vec<TokenStream2> = vec_children
        .iter()
        .map(|child| {
            let user_ty = &child.user_ty;
            child_factory_expr_(user_ty, &alloc_ctx)
        })
        .collect();
    let vec_elem_helpers: Vec<TokenStream2> = vec_children
        .iter()
        .map(|child| build_vec_elem_helper_(child, &state_ident, &alloc_ctx))
        .collect();
    let borrowed_user_slice_helpers: Vec<TokenStream2> =
        build_borrowed_user_slice_elem_helpers_(&borrowed_user_slices, &alloc_ctx);
    // `[Inner; N]` 的固定 arity 子机：每个位置惰性创建一个子机。
    let array_user_generic_params: Vec<TokenStream2> = array_user_children
        .iter()
        .enumerate()
        .map(|(ordinal, (_, _, elem_ty, _))| {
            let generic = format_ident!("__AUC{}", ordinal);
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #elem_ty>
            }
        })
        .collect();
    let array_user_factory_generic_params: Vec<TokenStream2> = array_user_children
        .iter()
        .enumerate()
        .map(|(ordinal, (_, _, elem_ty, _))| {
            let factory_generic = format_ident!("__AUF{}", ordinal);
            let generic = format_ident!("__AUC{}", ordinal);
            child_factory_generic_param_(&factory_generic, &generic, elem_ty, &alloc_ctx)
        })
        .collect();
    let array_user_generic_idents: Vec<Ident> = (0usize..array_user_children.len())
        .map(|ordinal| format_ident!("__AUC{}", ordinal))
        .collect();
    let array_user_factory_generic_idents: Vec<Ident> = (0usize..array_user_children.len())
        .map(|ordinal| format_ident!("__AUF{}", ordinal))
        .collect();
    let array_user_child_slots: Vec<Ident> = (0usize..array_user_children.len())
        .map(|ordinal| format_ident!("__child_array_user_{}_", ordinal))
        .collect();
    let array_user_factory_slots: Vec<Ident> = (0usize..array_user_children.len())
        .map(|ordinal| format_ident!("__child_array_user_factory_{}_", ordinal))
        .collect();
    let array_user_child_decls: Vec<TokenStream2> = array_user_children
        .iter()
        .enumerate()
        .map(|(ordinal, _)| {
            let slot = &array_user_child_slots[ordinal];
            let generic = &array_user_generic_idents[ordinal];
            let factory_slot = &array_user_factory_slots[ordinal];
            let factory_generic = &array_user_factory_generic_idents[ordinal];
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
            }
        })
        .collect();
    let array_user_child_params: Vec<TokenStream2> = (0usize..array_user_children.len())
        .map(|ordinal| {
            let factory_slot = &array_user_factory_slots[ordinal];
            let factory_generic = &array_user_factory_generic_idents[ordinal];
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let array_user_child_inits: Vec<TokenStream2> = (0usize..array_user_children.len())
        .map(|ordinal| {
            let slot = &array_user_child_slots[ordinal];
            let factory_slot = &array_user_factory_slots[ordinal];
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
            }
        })
        .collect();
    let array_user_child_ctor_args: Vec<TokenStream2> = array_user_children
        .iter()
        .map(|(_, _, elem_ty, _)| child_factory_expr_(elem_ty, &alloc_ctx))
        .collect();
    // owned 切片容器 + 用户类型元素：累积缓冲 `Vec<Inner, A>` 与子机。
    let owned_user_generic_params: Vec<TokenStream2> = owned_user_children
        .iter()
        .enumerate()
        .map(|(ordinal, (_, _, elem_ty, _, _, _))| {
            let generic = format_ident!("__OUC{}", ordinal);
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #elem_ty>
            }
        })
        .collect();
    let owned_user_factory_generic_params: Vec<TokenStream2> = owned_user_children
        .iter()
        .enumerate()
        .map(
            |(ordinal, (_, _, _elem_ty, _alloc_kind, _field_ty, user_ty))| {
                let factory_generic = format_ident!("__OUF{}", ordinal);
                let generic = format_ident!("__OUC{}", ordinal);
                child_factory_generic_param_(&factory_generic, &generic, user_ty, &alloc_ctx)
            },
        )
        .collect();
    let owned_user_generic_idents: Vec<Ident> = (0usize..owned_user_children.len())
        .map(|ordinal| format_ident!("__OUC{}", ordinal))
        .collect();
    let owned_user_factory_generic_idents: Vec<Ident> = (0usize..owned_user_children.len())
        .map(|ordinal| format_ident!("__OUF{}", ordinal))
        .collect();
    let owned_user_child_slots: Vec<Ident> = (0usize..owned_user_children.len())
        .map(|ordinal| format_ident!("__child_owned_user_{}_", ordinal))
        .collect();
    let owned_user_factory_slots: Vec<Ident> = (0usize..owned_user_children.len())
        .map(|ordinal| format_ident!("__child_owned_user_factory_{}_", ordinal))
        .collect();
    let owned_user_child_decls: Vec<TokenStream2> = owned_user_children
        .iter()
        .enumerate()
        .map(|(ordinal, _)| {
            let slot = &owned_user_child_slots[ordinal];
            let generic = &owned_user_generic_idents[ordinal];
            let factory_slot = &owned_user_factory_slots[ordinal];
            let factory_generic = &owned_user_factory_generic_idents[ordinal];
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
            }
        })
        .collect();
    let owned_user_child_params: Vec<TokenStream2> = (0usize..owned_user_children.len())
        .map(|ordinal| {
            let factory_slot = &owned_user_factory_slots[ordinal];
            let factory_generic = &owned_user_factory_generic_idents[ordinal];
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let owned_user_child_inits: Vec<TokenStream2> = (0usize..owned_user_children.len())
        .map(|ordinal| {
            let slot = &owned_user_child_slots[ordinal];
            let factory_slot = &owned_user_factory_slots[ordinal];
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
            }
        })
        .collect();
    let owned_user_child_ctor_args: Vec<TokenStream2> = owned_user_children
        .iter()
        .map(|(_, _, elem_ty, _, _, _)| child_factory_expr_(elem_ty, &alloc_ctx))
        .collect();
    let array_user_slot_decls: Vec<TokenStream2> = array_user_children
        .iter()
        .map(|(_, slot, elem_ty, len)| {
            quote! {
                #slot: [::core::option::Option<#elem_ty>; #len],
            }
        })
        .collect();
    let array_user_slot_inits: Vec<TokenStream2> = array_user_children
        .iter()
        .map(|(_, slot, _, _)| {
            quote! {
                #slot: ::core::array::from_fn(|_| ::core::option::Option::None),
            }
        })
        .collect();
    let owned_user_accum_decls: Vec<TokenStream2> = owned_user_children
        .iter()
        .map(|(_, accum, elem_ty, alloc_kind, _, _)| {
            let alloc_ty = alloc_kind.type_tokens_();
            quote! {
                #accum: ::abs_denco::allocator::Vec<#elem_ty, #alloc_ty>,
            }
        })
        .collect();
    let owned_user_accum_inits: Vec<TokenStream2> = owned_user_children
        .iter()
        .map(|(_, accum, _, alloc_kind, _, _)| {
            let alloc_expr = alloc_kind.alloc_value_new_();
            quote! {
                #accum: ::abs_denco::allocator::Vec::new_in(#alloc_expr),
            }
        })
        .collect();
    // 自由 map 字段：key 槽（`Option<K>`）与用户类型 value 子机。
    let map_key_fields: Vec<(usize, Type)> = fields
        .iter()
        .filter_map(|field| match field.wire {
            WireShape::MapLeaf { .. }
            | WireShape::MapUser { .. }
            | WireShape::MapNestedSeq { .. }
            | WireShape::WrappedLeaf { .. }
            | WireShape::WrappedUser { .. } => {
                Some((field.index, crate::schema_::map_key_ty_(&field.ty)))
            }
            _ => None,
        })
        .collect();
    let map_key_decls: Vec<TokenStream2> = map_key_fields
        .iter()
        .map(|(field_index, key_ty)| {
            let slot = format_ident!("__map_key_{}_", field_index);
            quote! { #slot: ::core::option::Option<#key_ty>, }
        })
        .collect();
    let map_key_inits: Vec<TokenStream2> = map_key_fields
        .iter()
        .map(|(field_index, _)| {
            let slot = format_ident!("__map_key_{}_", field_index);
            quote! { #slot: ::core::option::Option::None, }
        })
        .collect();
    let map_generic_params: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            let generic = &child.generic_ident;
            let user_ty = &child.user_ty;
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #user_ty>
            }
        })
        .collect();
    let map_factory_generic_params: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            child_factory_generic_param_(
                &child.factory_generic_ident,
                &child.generic_ident,
                &child.user_ty,
                &alloc_ctx,
            )
        })
        .collect();
    let map_generic_idents: Vec<&Ident> = map_children
        .iter()
        .map(|child| &child.generic_ident)
        .collect();
    let map_factory_generic_idents: Vec<&Ident> = map_children
        .iter()
        .map(|child| &child.factory_generic_ident)
        .collect();
    let map_child_decls: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            let slot = &child.child_slot;
            let generic = &child.generic_ident;
            let factory_slot = &child.factory_slot;
            let factory_generic = &child.factory_generic_ident;
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
            }
        })
        .collect();
    let map_child_params: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            let factory_slot = &child.factory_slot;
            let factory_generic = &child.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let map_child_inits: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            let slot = &child.child_slot;
            let factory_slot = &child.factory_slot;
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
            }
        })
        .collect();
    let map_child_ctor_args: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            let user_ty = &child.user_ty;
            child_factory_expr_(user_ty, &alloc_ctx)
        })
        .collect();
    // 嵌套内联序列与 map 内联序列：内层用户类型元素的子机泛型/槽/工厂。
    let nested_user_generic_params: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let generic = &user.generic_ident;
            let user_ty = &user.user_ty;
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #user_ty>
            }
        })
        .collect();
    let nested_user_factory_generic_params: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            child_factory_generic_param_(
                &user.factory_generic_ident,
                &user.generic_ident,
                &user.user_ty,
                &alloc_ctx,
            )
        })
        .collect();
    let nested_user_generic_idents: Vec<&Ident> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| &user.generic_ident)
        .collect();
    let nested_user_factory_generic_idents: Vec<&Ident> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| &user.factory_generic_ident)
        .collect();
    let nested_user_child_decls: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.slot;
            let generic = &user.generic_ident;
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            let active_slot = &user.active_slot;
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
                #active_slot: bool,
            }
        })
        .collect();
    let nested_user_child_params: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let nested_user_child_inits: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.slot;
            let factory_slot = &user.factory_slot;
            let active_slot = &user.active_slot;
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
                #active_slot: false,
            }
        })
        .collect();
    let nested_user_child_ctor_args: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let user_ty = &user.user_ty;
            child_factory_expr_(user_ty, &alloc_ctx)
        })
        .collect();
    let map_nested_user_generic_params: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let generic = &user.generic_ident;
            let user_ty = &user.user_ty;
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #user_ty>
            }
        })
        .collect();
    let map_nested_user_factory_generic_params: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            child_factory_generic_param_(
                &user.factory_generic_ident,
                &user.generic_ident,
                &user.user_ty,
                &alloc_ctx,
            )
        })
        .collect();
    let map_nested_user_generic_idents: Vec<&Ident> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| &user.generic_ident)
        .collect();
    let map_nested_user_factory_generic_idents: Vec<&Ident> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| &user.factory_generic_ident)
        .collect();
    let map_nested_user_child_decls: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.slot;
            let generic = &user.generic_ident;
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            let active_slot = &user.active_slot;
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
                #active_slot: bool,
            }
        })
        .collect();
    let map_nested_user_child_params: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let map_nested_user_child_inits: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.slot;
            let factory_slot = &user.factory_slot;
            let active_slot = &user.active_slot;
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
                #active_slot: false,
            }
        })
        .collect();
    let map_nested_user_child_ctor_args: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let user_ty = &user.user_ty;
            child_factory_expr_(user_ty, &alloc_ctx)
        })
        .collect();
    // 内层累积缓冲槽：按内层容器种类投影，每次内层序列头重置、内层结束时取走。
    // 内层累积槽的元素类型：内层元素是 `Option<...>` 时槽元素也是 `Option`。
    let mut inner_slots: Vec<(
        usize,
        crate::schema_::SeqContainerKind,
        Type,
        bool,
        AllocatorKind,
    )> = nested_children
        .iter()
        .map(|child| {
            (
                child.field_index,
                child.inner_container,
                child.inner_elem_ty.clone(),
                child.inner_elem_optional,
                child.inner_allocator.clone(),
            )
        })
        .collect();
    inner_slots.extend(map_nested_children.iter().map(|child| {
        (
            child.field_index,
            child.inner_container,
            child.inner_elem_ty.clone(),
            child.inner_elem_optional,
            child.inner_allocator.clone(),
        )
    }));
    let nested_inner_slot_decls: Vec<TokenStream2> = inner_slots
        .iter()
        .map(
            |(
                field_index,
                inner_container,
                inner_elem_ty,
                inner_elem_optional,
                inner_allocator,
            )| {
                let accum = format_ident!("__nested_inner_{}_", field_index);
                let path = inner_container.path_tokens_();
                let slot_elem_ty = if *inner_elem_optional {
                    quote! { ::core::option::Option<#inner_elem_ty> }
                } else {
                    quote! { #inner_elem_ty }
                };
                // P3-5d：内层容器带显式 allocator 时槽也要带 allocator 类型实参
                // （集合容器不支持 allocator，故 `None` 分支保持单参数形式）。
                let container_ty = if inner_allocator.is_none_() {
                    quote! { #path<#slot_elem_ty> }
                } else {
                    let alloc_ty = inner_allocator.type_tokens_();
                    quote! { #path<#slot_elem_ty, #alloc_ty> }
                };
                quote! {
                    #accum: #container_ty,
                }
            },
        )
        .collect();
    let nested_inner_slot_inits: Vec<TokenStream2> = inner_slots
        .iter()
        .map(|(field_index, inner_container, _, _, inner_allocator)| {
            let accum = format_ident!("__nested_inner_{}_", field_index);
            let new_expr = if inner_allocator.is_none_() {
                inner_container.new_expr_(&AllocatorKind::None)
            } else {
                let path = inner_container.path_tokens_();
                let alloc_expr = inner_allocator.alloc_value_new_();
                quote! { #path::new_in(#alloc_expr) }
            };
            quote! {
                #accum: #new_expr,
            }
        })
        .collect();
    // 内层用户类型元素「请求下一个元素」的 helper 方法。
    let nested_user_helpers: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref().map(|user| (child, user)))
        .map(|(child, user)| {
            build_nested_elem_helper_(
                child.field_index,
                user,
                child.inner_elem_optional,
                "nested",
                &alloc_ctx,
            )
        })
        .collect();
    let map_nested_user_helpers: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref().map(|user| (child, user)))
        .map(|(child, user)| {
            build_nested_elem_helper_(
                child.field_index,
                user,
                child.inner_elem_optional,
                "map_nested",
                &alloc_ctx,
            )
        })
        .collect();
    // `Vec<map>` / `Vec<Option<map>>` 字段：外层容器、元素 map 累积槽、key 槽与子机。
    let vec_map_generic_params: Vec<TokenStream2> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let generic = &user.generic_ident;
            let user_ty = &user.user_ty;
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #user_ty>
            }
        })
        .collect();
    let vec_map_factory_generic_params: Vec<TokenStream2> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            child_factory_generic_param_(
                &user.factory_generic_ident,
                &user.generic_ident,
                &user.user_ty,
                &alloc_ctx,
            )
        })
        .collect();
    let vec_map_generic_idents: Vec<&Ident> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| &user.generic_ident)
        .collect();
    let vec_map_factory_generic_idents: Vec<&Ident> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| &user.factory_generic_ident)
        .collect();
    let vec_map_child_decls: Vec<TokenStream2> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.child_slot;
            let generic = &user.generic_ident;
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
            }
        })
        .collect();
    let vec_map_child_params: Vec<TokenStream2> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let vec_map_child_inits: Vec<TokenStream2> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.child_slot;
            let factory_slot = &user.factory_slot;
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
            }
        })
        .collect();
    let vec_map_child_ctor_args: Vec<TokenStream2> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let user_ty = &user.user_ty;
            child_factory_expr_(user_ty, &alloc_ctx)
        })
        .collect();
    let vec_map_slot_decls: Vec<TokenStream2> = vec_map_children
        .iter()
        .map(|child| {
            let map_slot = &child.map_slot;
            let key_slot = &child.key_slot;
            let elem_map_ty = &child.elem_map_ty;
            let key_ty = crate::schema_::map_key_ty_(elem_map_ty);
            quote! {
                #map_slot: ::core::option::Option<#elem_map_ty>,
                #key_slot: ::core::option::Option<#key_ty>,
            }
        })
        .collect();
    let vec_map_slot_inits: Vec<TokenStream2> = vec_map_children
        .iter()
        .map(|child| {
            let map_slot = &child.map_slot;
            let key_slot = &child.key_slot;
            quote! {
                #map_slot: ::core::option::Option::None,
                #key_slot: ::core::option::Option::None,
            }
        })
        .collect();
    let borrowed_user_slice_generic_params: Vec<TokenStream2> = borrowed_user_slices
        .iter()
        .map(|child| {
            let generic = &child.child_generic;
            let elem_ty = &child.elem_ty;
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #elem_ty>
            }
        })
        .collect();
    let borrowed_user_slice_factory_generic_params: Vec<TokenStream2> = borrowed_user_slices
        .iter()
        .map(|child| {
            child_factory_generic_param_(
                &child.factory_generic,
                &child.child_generic,
                &child.elem_ty,
                &alloc_ctx,
            )
        })
        .collect();
    let borrowed_user_slice_generic_idents: Vec<&Ident> = borrowed_user_slices
        .iter()
        .map(|child| &child.child_generic)
        .collect();
    let borrowed_user_slice_factory_generic_idents: Vec<&Ident> = borrowed_user_slices
        .iter()
        .map(|child| &child.factory_generic)
        .collect();
    let borrowed_user_slice_child_decls: Vec<TokenStream2> = borrowed_user_slices
        .iter()
        .map(|child| {
            let slot = &child.child_slot;
            let generic = &child.child_generic;
            let factory_slot = &child.factory_slot;
            let factory_generic = &child.factory_generic;
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
            }
        })
        .collect();
    let borrowed_user_slice_child_params: Vec<TokenStream2> = borrowed_user_slices
        .iter()
        .map(|child| {
            let factory_slot = &child.factory_slot;
            let factory_generic = &child.factory_generic;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let borrowed_user_slice_child_inits: Vec<TokenStream2> = borrowed_user_slices
        .iter()
        .map(|child| {
            let slot = &child.child_slot;
            let factory_slot = &child.factory_slot;
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
            }
        })
        .collect();
    let borrowed_user_slice_ctor_args: Vec<TokenStream2> = borrowed_user_slices
        .iter()
        .map(|child| {
            let elem_ty = &child.elem_ty;
            child_factory_expr_(elem_ty, &alloc_ctx)
        })
        .collect();
    let borrowed_user_slice_accum_decls: Vec<TokenStream2> = borrowed_user_slices
        .iter()
        .map(|child| {
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_ty = alloc_kind.type_tokens_();
            let accum = &child.accum;
            let elem_ty = &child.elem_ty;
            quote! {
                #accum: ::abs_denco::allocator::Vec<#elem_ty, #alloc_ty>,
            }
        })
        .collect();
    let borrowed_user_slice_accum_inits: Vec<TokenStream2> = borrowed_user_slices
        .iter()
        .map(|child| {
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_expr = alloc_kind.alloc_value_new_();
            let accum = &child.accum;
            quote! {
                #accum: ::abs_denco::allocator::Vec::new_in(#alloc_expr),
            }
        })
        .collect();
    let all_generic_params: Vec<TokenStream2> = generic_params
        .iter()
        .chain(vec_generic_params.iter())
        .chain(vec_factory_generic_params.iter())
        .chain(array_user_generic_params.iter())
        .chain(array_user_factory_generic_params.iter())
        .chain(owned_user_generic_params.iter())
        .chain(owned_user_factory_generic_params.iter())
        .chain(map_generic_params.iter())
        .chain(map_factory_generic_params.iter())
        .chain(nested_user_generic_params.iter())
        .chain(nested_user_factory_generic_params.iter())
        .chain(map_nested_user_generic_params.iter())
        .chain(map_nested_user_factory_generic_params.iter())
        .chain(vec_map_generic_params.iter())
        .chain(vec_map_factory_generic_params.iter())
        .chain(borrowed_user_slice_generic_params.iter())
        .chain(borrowed_user_slice_factory_generic_params.iter())
        .cloned()
        .collect();
    let all_generic_idents: Vec<&Ident> = generic_idents
        .iter()
        .copied()
        .chain(vec_generic_idents.iter().copied())
        .chain(vec_factory_generic_idents.iter().copied())
        .chain(array_user_generic_idents.iter())
        .chain(array_user_factory_generic_idents.iter())
        .chain(owned_user_generic_idents.iter())
        .chain(owned_user_factory_generic_idents.iter())
        .chain(map_generic_idents.iter().copied())
        .chain(map_factory_generic_idents.iter().copied())
        .chain(nested_user_generic_idents.iter().copied())
        .chain(nested_user_factory_generic_idents.iter().copied())
        .chain(map_nested_user_generic_idents.iter().copied())
        .chain(map_nested_user_factory_generic_idents.iter().copied())
        .chain(vec_map_generic_idents.iter().copied())
        .chain(vec_map_factory_generic_idents.iter().copied())
        .chain(borrowed_user_slice_generic_idents.iter().copied())
        .chain(borrowed_user_slice_factory_generic_idents.iter().copied())
        .collect();
    let all_child_decls: Vec<TokenStream2> = child_decls
        .iter()
        .chain(vec_child_decls.iter())
        .chain(array_user_child_decls.iter())
        .chain(owned_user_child_decls.iter())
        .chain(map_child_decls.iter())
        .chain(nested_user_child_decls.iter())
        .chain(map_nested_user_child_decls.iter())
        .chain(vec_map_child_decls.iter())
        .chain(borrowed_user_slice_child_decls.iter())
        .cloned()
        .collect();
    let all_child_params: Vec<TokenStream2> = child_params
        .iter()
        .chain(vec_child_params.iter())
        .chain(array_user_child_params.iter())
        .chain(owned_user_child_params.iter())
        .chain(map_child_params.iter())
        .chain(nested_user_child_params.iter())
        .chain(map_nested_user_child_params.iter())
        .chain(vec_map_child_params.iter())
        .chain(borrowed_user_slice_child_params.iter())
        .cloned()
        .collect();
    let all_child_inits: Vec<TokenStream2> = child_inits
        .iter()
        .chain(vec_child_inits.iter())
        .chain(array_user_child_inits.iter())
        .chain(owned_user_child_inits.iter())
        .chain(map_child_inits.iter())
        .chain(nested_user_child_inits.iter())
        .chain(map_nested_user_child_inits.iter())
        .chain(vec_map_child_inits.iter())
        .chain(borrowed_user_slice_child_inits.iter())
        .cloned()
        .collect();
    let owned_slot_decls: Vec<TokenStream2> = owned_children
        .iter()
        .map(|(_, aux, elem_ty, alloc_kind, _, _, _)| {
            let alloc_ty = alloc_kind.type_tokens_();
            quote! {
                #aux: ::abs_denco::allocator::Vec<#elem_ty, #alloc_ty>,
            }
        })
        .collect();
    let owned_slot_inits: Vec<TokenStream2> = owned_children
        .iter()
        .map(|(_, aux, _, alloc_kind, _, _, _)| {
            let alloc_expr = alloc_kind.alloc_value_new_();
            quote! {
                #aux: ::abs_denco::allocator::Vec::new_in(#alloc_expr),
            }
        })
        .collect();
    let borrowed_slice_slot_decls: Vec<TokenStream2> = borrowed_slices
        .iter()
        .map(|child| {
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_ty = alloc_kind.type_tokens_();
            let accum = &child.accum;
            let elem_ty = &child.elem_ty;
            quote! {
                #accum: ::abs_denco::allocator::Vec<#elem_ty, #alloc_ty>,
            }
        })
        .collect();
    let borrowed_slice_slot_inits: Vec<TokenStream2> = borrowed_slices
        .iter()
        .map(|child| {
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_expr = alloc_kind.alloc_value_new_();
            let accum = &child.accum;
            quote! {
                #accum: ::abs_denco::allocator::Vec::new_in(#alloc_expr),
            }
        })
        .collect();
    let array_slot_decls: Vec<TokenStream2> = array_field_slots
        .iter()
        .map(|(_, slot, elem_ty, len, _)| {
            quote! {
                #slot: [::core::option::Option<#elem_ty>; #len],
            }
        })
        .collect();
    let array_slot_inits: Vec<TokenStream2> = array_field_slots
        .iter()
        .map(|(_, slot, _, _, _)| {
            quote! {
                #slot: ::core::array::from_fn(|_| ::core::option::Option::None),
            }
        })
        .collect();
    let all_child_ctor_args: Vec<TokenStream2> = child_ctor_args
        .iter()
        .chain(vec_child_ctor_args.iter())
        .chain(array_user_child_ctor_args.iter())
        .chain(owned_user_child_ctor_args.iter())
        .chain(map_child_ctor_args.iter())
        .chain(nested_user_child_ctor_args.iter())
        .chain(map_nested_user_child_ctor_args.iter())
        .chain(vec_map_child_ctor_args.iter())
        .chain(borrowed_user_slice_ctor_args.iter())
        .cloned()
        .collect();
    let child_field_slots: Vec<(usize, Ident, bool)> = children
        .iter()
        .map(|child| (child.field_index, child.slot_ident.clone(), child.optional))
        .collect();
    let provider_field_decls: Vec<TokenStream2> = provider_field_idents
        .iter()
        .zip(&provider_generic_idents)
        .map(|(field, generic)| {
            // provider 字段在「有 allocator 参数但所有分配点都是具体 allocator」
            // 的极端形状下可能不被读取；显式 allow，避免把 lint 泄漏到用户 crate。
            quote! { #[allow(dead_code)] #field: #generic, }
        })
        .collect();
    let provider_new_params: Vec<TokenStream2> = provider_param_idents
        .iter()
        .zip(&provider_generic_idents)
        .map(|(param, generic)| quote! { #param: #generic, })
        .collect();
    let provider_field_inits: Vec<TokenStream2> = provider_field_idents
        .iter()
        .zip(&provider_param_idents)
        .map(|(field, param)| quote! { #field: #param, })
        .collect();
    let entry_impl_params = schema.decode_entry_impl_params_();
    let old_entry_doc = old_entry_doc_tokens_(schema);
    // P3-5a：借用切片的元素类型必须比字段声明生命周期活得久。`Box::leak` 要求
    // `Box<[T], A>: 'l`，即 `T: 'l` 且 `A: 'l`；后者由
    // `allocator_outlives_bounds_` 提供，前者按元素声明类型显式生成（仅
    // 用户类型元素 `SliceUser`；leaf 元素的 `T: 'l` 平凡，无需生成）。
    let borrowed_elem_bounds: Vec<TokenStream2> = borrowed_user_slices
        .iter()
        .filter_map(|child| {
            let ty = &fields.get(child.field_index)?.ty;
            let (lifetime, _) = crate::schema_::borrowed_slice_ty_parts_(ty)?;
            let elem_ty = &child.elem_ty;
            Some(quote! { #elem_ty: #lifetime })
        })
        .collect();
    let entry_tokens = build_decode_entry_tokens_(
        schema,
        &decoder_ident,
        &all_child_ctor_args,
        &borrowed_elem_bounds,
    );
    let old_entry_where = &entry_tokens.old_where;
    let old_entry_body = &entry_tokens.old_body;
    let public_in_entry = &entry_tokens.public_in_entry;
    let hidden_entry = &entry_tokens.hidden_entry;
    let trait_impl_where = &entry_tokens.trait_impl_where;

    let slot_idents: Vec<_> = (0usize..field_count)
        .map(|index| format_ident!("__slot_{}_", index))
        .collect();
    let slot_decls: Vec<TokenStream2> = fields
        .iter()
        .zip(&slot_idents)
        .map(|(field, slot)| {
            let ty = &field.ty;
            if field.presence == Presence::Skipped {
                quote! { #slot: #ty, }
            } else if optional_map_slot_(field) {
                // 可选 map 的槽直接存内层 map：解析期间 map 边读边插入，
                // `Option<map>` 的外层 `Some`/`None` 由槽本身表达。
                let inner = crate::schema_::strip_option_ty_(&field.ty);
                quote! { #slot: ::core::option::Option<#inner>, }
            } else {
                quote! { #slot: ::core::option::Option<#ty>, }
            }
        })
        .collect();
    let slot_inits: Vec<TokenStream2> = fields
        .iter()
        .zip(&slot_idents)
        .map(|(field, slot)| {
            if field.presence == Presence::Skipped {
                quote! { #slot: ::core::default::Default::default(), }
            } else {
                quote! { #slot: ::core::option::Option::None, }
            }
        })
        .collect();

    let struct_generic_params: Vec<TokenStream2> = schema
        .decode_machine_params_()
        .into_iter()
        .chain(all_generic_params.iter().cloned())
        .collect();
    let struct_generic_args: Vec<TokenStream2> = schema
        .decode_machine_args_()
        .into_iter()
        .chain(all_generic_idents.iter().map(|ident| quote! { #ident }))
        .collect();
    let MatchArms {
        name: match_name_arms,
        tag: match_tag_arms,
        index: match_index_arms,
    } = build_match_arms_(fields);
    let field_dispatch_arms = build_field_dispatch_arms_(
        fields,
        &state_ident,
        &child_field_slots,
        &vec_children,
        &array_field_slots,
        &owned_children,
        &seq_machines,
    );
    let value_arms = build_value_arms_(fields, &slot_idents, &state_ident, &alloc_ctx);
    let mut seq_begin_arms = build_seq_begin_arms_(fields, &slot_idents, &state_ident);
    let mut seq_null_arms = build_seq_null_arms_(fields, &slot_idents, &state_ident);
    let seq_value_arms = build_seq_value_arms_(fields, &slot_idents, &alloc_ctx);
    let seq_end_arms = build_seq_end_arms_(fields, &state_ident);
    let seq_machine_null_arms =
        build_seq_machine_null_arms_(&seq_machines, &slot_idents, &state_ident);
    let seq_machine_event_arms =
        build_seq_machine_event_arms_(&seq_machines, &slot_idents, &state_ident);
    seq_begin_arms.extend(build_vec_seq_begin_arms_(&vec_children, &state_ident));
    seq_null_arms.extend(build_vec_seq_null_arms_(&vec_children, &state_ident));
    seq_begin_arms.extend(build_vec_map_seq_begin_arms_(
        &vec_map_children,
        &state_ident,
    ));
    seq_null_arms.extend(build_vec_map_seq_null_arms_(
        &vec_map_children,
        &state_ident,
    ));
    let vec_map_elem_arms = build_vec_map_elem_arms_(&vec_map_children, &state_ident);
    let vec_map_key_arms = build_vec_map_key_arms_(&vec_map_children, &state_ident, &alloc_ctx);
    let vec_map_leaf_value_arms =
        build_vec_map_leaf_value_arms_(&vec_map_children, &state_ident, &alloc_ctx);
    let vec_map_end_arms = build_vec_map_end_arms_(&vec_map_children, &state_ident);
    let vec_map_child_arms = build_vec_map_child_arms_(&vec_map_children, &state_ident);
    let mut seq_user_arms = build_vec_seq_user_arms_(&vec_children, &state_ident);
    seq_user_arms.extend(build_owned_user_event_arms_(
        &owned_user_children,
        &owned_user_child_slots,
        &owned_user_factory_slots,
        &state_ident,
        &alloc_ctx,
    ));
    seq_user_arms.extend(build_borrowed_user_slice_user_arms_(
        &borrowed_user_slices,
        &state_ident,
    ));
    let mut seq_user_next_arms = build_vec_seq_user_next_arms_(&vec_children, &state_ident);
    seq_user_next_arms.extend(build_owned_user_next_arms_(
        &owned_user_children,
        &owned_user_child_slots,
        fields,
        &state_ident,
    ));
    seq_user_next_arms.extend(build_borrowed_user_slice_next_arms_(
        &borrowed_user_slices,
        &state_ident,
        &alloc_ctx,
    ));
    let mut array_begin_arms = build_array_begin_arms_(&array_field_slots, &state_ident);
    array_begin_arms.extend(build_array_user_begin_arms_(
        &array_user_children,
        &array_user_child_slots,
        &array_user_factory_slots,
        &state_ident,
        &alloc_ctx,
    ));
    let array_null_arms = build_array_null_arms_(fields, &state_ident);
    let map_begin_arms =
        build_map_begin_event_arms_(fields, &slot_idents, &map_children, &state_ident);
    let map_null_arms = build_map_null_arms_(fields, &state_ident);
    let map_key_arms = build_map_key_arms_(fields, &map_children, &state_ident, &alloc_ctx);
    let map_leaf_value_arms = build_map_leaf_value_arms_(fields, &state_ident, &alloc_ctx);
    let map_child_arms = build_map_child_arms_(fields, &map_children, &state_ident);
    let map_end_arms = build_map_end_arms_(fields, &state_ident);
    // 嵌套内联序列 / map 内联序列的状态机分支。
    seq_begin_arms.extend(build_nested_seq_begin_arms_(&nested_children, &state_ident));
    seq_null_arms.extend(build_nested_seq_null_arms_(&nested_children, &state_ident));
    let nested_outer_arms =
        build_nested_outer_arms_(&nested_children, &state_ident, &slot_idents, &alloc_ctx);
    let nested_inner_arms =
        build_nested_inner_leaf_arms_(&nested_children, &state_ident, &slot_idents, &alloc_ctx);
    let nested_inner_user_arms = build_nested_inner_user_arms_(&nested_children, &state_ident);
    let map_nested_begin_arms =
        build_map_nested_begin_arms_(&map_nested_children, &state_ident, &alloc_ctx);
    let map_nested_elem_arms =
        build_map_nested_elem_arms_(&map_nested_children, &state_ident, &slot_idents, &alloc_ctx);
    let map_nested_user_arms = build_map_nested_user_arms_(&map_nested_children, &state_ident);
    let array_user_value_arms = build_array_user_value_arms_(
        &array_user_children,
        &array_user_child_slots,
        &array_user_factory_slots,
        &state_ident,
        &alloc_ctx,
    );
    let array_user_end_arms =
        build_array_user_end_arms_(&array_user_children, fields, &state_ident);
    let (owned_seq_begin_arms, owned_bytes_arms, mut owned_seq_value_arms, mut owned_seq_end_arms) =
        build_owned_arms_(&owned_children, fields, &state_ident, &alloc_ctx);
    seq_begin_arms.extend(owned_seq_begin_arms);
    seq_begin_arms.extend(build_borrowed_slice_begin_arms_(
        &borrowed_slices,
        &state_ident,
        &alloc_ctx,
    ));
    seq_null_arms.extend(build_borrowed_slice_null_arms_(
        &borrowed_slices,
        &state_ident,
    ));
    seq_begin_arms.extend(build_borrowed_user_slice_begin_arms_(
        &borrowed_user_slices,
        &state_ident,
        &alloc_ctx,
    ));
    seq_null_arms.extend(build_borrowed_user_slice_null_arms_(
        &borrowed_user_slices,
        &state_ident,
    ));
    owned_seq_value_arms.extend(build_borrowed_slice_value_arms_(
        &borrowed_slices,
        &state_ident,
        &alloc_ctx,
    ));
    owned_seq_end_arms.extend(build_borrowed_slice_end_arms_(
        &borrowed_slices,
        &state_ident,
        &alloc_ctx,
    ));
    seq_begin_arms.extend(build_owned_user_begin_arms_(
        &owned_user_children,
        &owned_user_child_slots,
        &owned_user_factory_slots,
        &state_ident,
        &alloc_ctx,
    ));
    let array_value_arms = build_array_value_arms_(&array_field_slots, &state_ident, &alloc_ctx);
    let array_end_arms = build_array_end_arms_(&array_field_slots, fields, &state_ident);
    let child_event_arms: Vec<TokenStream2> = children
        .iter()
        .filter(|child| !child.optional)
        .map(|child| {
            let field_index = child.field_index;
            let child_slot = &child.slot_ident;
            let value_slot = format_ident!("__slot_{}_", field_index);
            let wrap_output = match child.wrapper {
                Some(container) => container.wrap_expr_(quote! { __output }, &child.allocator),
                None => quote! { __output },
            };
            quote! {
                #field_index => {
                    let __action = match self.#child_slot.as_mut() {
                        ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    if matches!(__action, DecodeAction::Done) {
                        let Some(__child) = self.#child_slot.take() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        let __output = match __child.finish() {
                            ::core::result::Result::Ok(__output) => {
                                #wrap_output
                            }
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                        self.#value_slot = ::core::option::Option::Some(__output);
                        self.state_ = #state_ident::Fields;
                        ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                    } else {
                        ::core::result::Result::Ok(__action)
                    }
                }
            }
        })
        .collect();
    let child_opt_event_arms: Vec<TokenStream2> = children
        .iter()
        .filter(|child| child.optional)
        .map(|child| {
            let field_index = child.field_index;
            let child_slot = &child.slot_ident;
            let value_slot = format_ident!("__slot_{}_", field_index);
            let wrap_output = match child.wrapper {
                Some(container) => container.wrap_expr_(quote! { __output }, &child.allocator),
                None => quote! { __output },
            };
            quote! {
                #field_index => {
                    if matches!(__event, TokenEvent::Null) {
                        let _ = self.#child_slot.take();
                        self.#value_slot = ::core::option::Option::Some(
                            ::core::option::Option::None,
                        );
                        self.state_ = #state_ident::Fields;
                        return ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd);
                    }
                    let __action = match self.#child_slot.as_mut() {
                        ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    if matches!(__action, DecodeAction::Done) {
                        let Some(__child) = self.#child_slot.take() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        match __child.finish() {
                            ::core::result::Result::Ok(__output) => {
                                let __output = #wrap_output;
                                self.#value_slot = ::core::option::Option::Some(
                                    ::core::option::Option::Some(__output),
                                );
                            }
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                        self.state_ = #state_ident::Fields;
                        ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                    } else {
                        ::core::result::Result::Ok(__action)
                    }
                }
            }
        })
        .collect();
    let output_fields: Vec<TokenStream2> = fields
        .iter()
        .zip(&slot_idents)
        .map(|(field, slot)| {
            let field_ident = &field.ident;
            match field.presence {
                Presence::Required => quote! {
                    #field_ident: match self.#slot.take() {
                        ::core::option::Option::Some(__value) => __value,
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                ::abs_denco::message::TrMessageError::MissingField,
                            );
                        }
                    },
                },
                Presence::Optional if optional_map_slot_(field) => quote! {
                    #field_ident: self.#slot.take(),
                },
                Presence::Optional | Presence::Default => quote! {
                    #field_ident: self.#slot.take().unwrap_or_default(),
                },
                Presence::Skipped => quote! {
                    #field_ident: ::core::default::Default::default(),
                },
            }
        })
        .collect();

    Ok(quote! {
        #(#seq_machine_definitions)*

        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum #state_ident {
            Start,
            Fields,
            Value(usize),
            SeqBegin(usize),
            SeqBeginOrNull(usize),
            SeqElem(usize),
            MachineSeqStart(usize),
            MachineSeq(usize),
            SeqUser(usize),
            SeqUserAwaitNext(usize),
            SeqMapElem(usize),
            SeqMapKey(usize),
            SeqMapLeafValue(usize),
            SeqMapChild(usize),
            NestedOuterElem(usize),
            NestedInnerElem(usize),
            NestedInnerUser(usize),
            MapBegin(usize),
            MapBeginOrNull(usize),
            MapKey(usize),
            MapLeafValue(usize),
            MapChild(usize),
            MapNestedBegin(usize),
            MapNestedElem(usize),
            MapNestedUser(usize),
            ArrayBegin(usize),
            ArrayBeginOrNull(usize),
            ArrayValue(usize, usize),
            ArrayEnd(usize),
            ArrayUserValue(usize, usize),
            ArrayUserEnd(usize),
            OwnedBytes(usize),
            SeqOwned(usize),
            Child(usize),
            ChildOpt(usize),
            Done,
        }

        /// 按 schema 把解码侧 `FieldKey` 映射为字段下标。
        #[allow(non_snake_case)]
        fn #match_fn_ident(
            __key: ::abs_denco::message::FieldKey<'_>,
        ) -> ::core::option::Option<usize> {
            match __key {
                ::abs_denco::message::FieldKey::Name(__text) => {
                    #(#match_name_arms)*
                    ::core::option::Option::None
                }
                ::abs_denco::message::FieldKey::Tag(__tag) => {
                    #(#match_tag_arms)*
                    ::core::option::Option::None
                }
                ::abs_denco::message::FieldKey::Index(__index) => {
                    #(#match_index_arms)*
                    ::core::option::Option::None
                }
            }
        }

        #[allow(non_camel_case_types)]
        struct #decoder_ident<#(#struct_generic_params),*> {
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            seen_: u64,
            last_index_: ::core::option::Option<usize>,
            output_: ::core::option::Option<#self_ty>,
            #(#provider_field_decls)*
            #(#slot_decls)*
            #(#seq_machine_slot_decls)*
            #(#array_slot_decls)*
            #(#array_user_slot_decls)*
            #(#owned_slot_decls)*
            #(#borrowed_slice_slot_decls)*
            #(#borrowed_user_slice_accum_decls)*
            #(#owned_user_accum_decls)*
            #(#map_key_decls)*
            #(#vec_map_slot_decls)*
            #(#nested_inner_slot_decls)*
            #(#all_child_decls)*
        }

        impl<#(#struct_generic_params),*> #decoder_ident<#(#struct_generic_args),*> {
            #[allow(clippy::too_many_arguments)]
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #(#all_child_params,)*
                #(#provider_new_params)*
            ) -> Self {
                #decoder_ident {
                    config_: config,
                    state_: #state_ident::Start,
                    seen_: 0u64,
                    last_index_: ::core::option::Option::None,
                    output_: ::core::option::Option::None,
                    #(#slot_inits)*
                    #(#seq_machine_slot_inits)*
                    #(#array_slot_inits)*
                    #(#array_user_slot_inits)*
                    #(#owned_slot_inits)*
                    #(#borrowed_slice_slot_inits)*
                    #(#borrowed_user_slice_accum_inits)*
                    #(#owned_user_accum_inits)*
                    #(#map_key_inits)*
                    #(#vec_map_slot_inits)*
                    #(#nested_inner_slot_inits)*
                    #(#all_child_inits)*
                    #(#provider_field_inits)*
                }
            }

            #(#vec_elem_helpers)*
            #(#borrowed_user_slice_helpers)*
            #(#nested_user_helpers)*
            #(#map_nested_user_helpers)*
        }

        #[automatically_derived]
        impl<#(#struct_generic_params),*> ::abs_denco::message::TrMessageDecoder
            for #decoder_ident<#(#struct_generic_args),*>
        #trait_impl_where
        {
            type Output = #self_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                ::abs_denco::message::DecodeAction::NeedStructBegin { key_width: #tag_width }
            }

            fn on_event(
                &mut self,
                __event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                use ::abs_denco::message::{
                    DecodeAction, DuplicatePolicy, FieldKey, OrderPolicy, TokenEvent,
                    TrMessageError, UnknownPolicy,
                };
                match (self.state_, __event) {
                    (#state_ident::Start, TokenEvent::StructBegin { .. }) => {
                        self.state_ = #state_ident::Fields;
                        ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                    }
                    (#state_ident::Fields, TokenEvent::FieldKey(__key)) => {
                        let Some(__index) = #match_fn_ident(__key) else {
                            return match self.config_.unknown {
                                UnknownPolicy::Skip => {
                                    ::core::result::Result::Ok(DecodeAction::SkipValue)
                                }
                                UnknownPolicy::Error => ::core::result::Result::Err(
                                    TrMessageError::UnknownField,
                                ),
                            };
                        };
                        if self.seen_ & (1u64 << __index) != 0u64 {
                            match self.config_.duplicate {
                                DuplicatePolicy::Error => {
                                    return ::core::result::Result::Err(
                                        TrMessageError::DuplicateField,
                                    );
                                }
                                DuplicatePolicy::First => {
                                    return ::core::result::Result::Ok(DecodeAction::SkipValue);
                                }
                                DuplicatePolicy::Last => {}
                            }
                        }
                        if self.config_.order == OrderPolicy::Fixed
                            && let ::core::option::Option::Some(__last) = self.last_index_
                            && __index <= __last
                        {
                            return ::core::result::Result::Err(TrMessageError::OrderViolation);
                        }
                        self.last_index_ = ::core::option::Option::Some(__index);
                        self.seen_ |= 1u64 << __index;
                        match __index {
                            #(#field_dispatch_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::Value(__index), TokenEvent::Value { kind, value }) => {
                        match __index {
                            #(#value_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::SeqBegin(__index)
                        | #state_ident::SeqBeginOrNull(__index),
                        TokenEvent::SeqBegin { .. },
                    ) => match __index {
                        #(#seq_begin_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::SeqBeginOrNull(__index), TokenEvent::Null) => {
                        match __index {
                            #(#seq_null_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::SeqElem(__index), TokenEvent::Value { kind, value }) => {
                        match __index {
                            #(#seq_value_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::SeqElem(__index), TokenEvent::SeqEnd) => match __index {
                        #(#seq_end_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::MachineSeqStart(__index), TokenEvent::Null) => {
                        match __index {
                            #(#seq_machine_null_arms)*
                            _ => ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            ),
                        }
                    }
                    (
                        #state_ident::MachineSeqStart(__index)
                        | #state_ident::MachineSeq(__index),
                        __event,
                    ) => match __index {
                        #(#seq_machine_event_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::ArrayBegin(__index)
                        | #state_ident::ArrayBeginOrNull(__index),
                        TokenEvent::SeqBegin { count },
                    ) => match __index {
                        #(#array_begin_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::ArrayBeginOrNull(__index), TokenEvent::Null) => match __index {
                        #(#array_null_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::ArrayValue(__index, __offset),
                        TokenEvent::Value { kind, value },
                    ) => match (__index, __offset) {
                        #(#array_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::ArrayEnd(__index), TokenEvent::SeqEnd) => match __index {
                        #(#array_end_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::ArrayUserValue(__index, __offset),
                        __event,
                    ) => match __index {
                        #(#array_user_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::ArrayUserEnd(__index), TokenEvent::SeqEnd) => match __index {
                        #(#array_user_end_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::OwnedBytes(__index), TokenEvent::Value { kind, value }) => match __index {
                        #(#owned_bytes_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::SeqOwned(__index), TokenEvent::Value { kind, value }) => match __index {
                        #(#owned_seq_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::SeqOwned(__index), TokenEvent::SeqEnd) => match __index {
                        #(#owned_seq_end_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::SeqUserAwaitNext(__field), __event) => {
                        match __field {
                            #(#seq_user_next_arms)*
                            _ => ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            ),
                        }
                    }
                    (#state_ident::SeqUser(__field), __event) => match __field {
                        #(#seq_user_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::SeqMapElem(__index), __event) => match __index {
                        #(#vec_map_elem_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::SeqMapKey(__index),
                        TokenEvent::Value { kind, value },
                    ) => match __index {
                        #(#vec_map_key_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::SeqMapKey(__index), TokenEvent::MapEnd) => match __index {
                        #(#vec_map_end_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::SeqMapLeafValue(__index),
                        TokenEvent::Value { kind, value },
                    ) => match __index {
                        #(#vec_map_leaf_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::SeqMapChild(__index), __event) => match __index {
                        #(#vec_map_child_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::NestedOuterElem(__index), __event) => match __index {
                        #(#nested_outer_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::NestedInnerElem(__index), __event) => match __index {
                        #(#nested_inner_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::NestedInnerUser(__index), __event) => match __index {
                        #(#nested_inner_user_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::MapBegin(__index)
                        | #state_ident::MapBeginOrNull(__index),
                        TokenEvent::MapBegin { .. },
                    ) => match __index {
                        #(#map_begin_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::MapBeginOrNull(__index), TokenEvent::Null) => match __index {
                        #(#map_null_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::MapKey(__index),
                        TokenEvent::Value { kind, value },
                    ) => match __index {
                        #(#map_key_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::MapKey(__index), TokenEvent::MapEnd) => match __index {
                        #(#map_end_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::MapLeafValue(__index),
                        TokenEvent::Value { kind, value },
                    ) => match __index {
                        #(#map_leaf_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::MapChild(__index), __event) => match __index {
                        #(#map_child_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::MapNestedBegin(__index), __event) => match __index {
                        #(#map_nested_begin_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::MapNestedElem(__index), __event) => match __index {
                        #(#map_nested_elem_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::MapNestedUser(__index), __event) => match __index {
                        #(#map_nested_user_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::Child(__field), __event) => match __field {
                        #(#child_event_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::ChildOpt(__field), __event) => match __field {
                        #(#child_opt_event_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::Fields, TokenEvent::StructEnd) => {
                        self.output_ = ::core::option::Option::Some(#ident {
                            #(#output_fields)*
                        });
                        self.state_ = #state_ident::Done;
                        ::core::result::Result::Ok(DecodeAction::Done)
                    }
                    _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                }
            }

            fn finish(mut self) -> ::core::result::Result<#self_ty, Self> {
                match self.output_.take() {
                    ::core::option::Option::Some(__output) => {
                        ::core::result::Result::Ok(__output)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }

        impl<#(#entry_impl_params),*> #self_ty {
            #old_entry_doc
            #[automatically_derived]
            pub fn #decoder_name(
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                + use<#(#user_generic_args),*>
            #old_entry_where
            {
                #old_entry_body
            }

            #public_in_entry
            #hidden_entry
        }
    })
}

/// `FieldKey` 三种形态的匹配分支。
struct MatchArms {
    name: Vec<TokenStream2>,
    tag: Vec<TokenStream2>,
    index: Vec<TokenStream2>,
}

/// 生成 `FieldKey` → 字段下标 的匹配分支（skip 字段不参与匹配）。
fn build_match_arms_(fields: &[FieldSchema]) -> MatchArms {
    let mut name = Vec::new();
    let mut tag = Vec::new();
    let mut index = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let mut names = vec![field.name.clone()];
        names.extend(field.aliases.iter().cloned());
        for alias in names {
            name.push(quote! {
                if __text == #alias {
                    return ::core::option::Option::Some(#field_index);
                }
            });
        }
        let field_tag = field.tag;
        tag.push(quote! {
            if __tag == #field_tag {
                return ::core::option::Option::Some(#field_index);
            }
        });
        index.push(quote! {
            if __index == #field_index {
                return ::core::option::Option::Some(#field_index);
            }
        });
    }
    MatchArms { name, tag, index }
}

/// `FieldKey` 命中字段后，设置状态并返回下一个动作。
fn build_field_dispatch_arms_(
    fields: &[FieldSchema],
    state_ident: &Ident,
    child_field_slots: &[(usize, Ident, bool)],
    _vec_children: &[StructVecChildDec],
    _array_children: &[(usize, Ident, Type, usize, LeafKind)],
    _owned_children: &[(
        usize,
        Ident,
        Type,
        AllocatorKind,
        TokenStream2,
        LeafKind,
        Type,
    )],
    seq_machines: &[SeqMachineDec],
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        // CP2 batch 1：`Vec<leaf>` 字段改走可组合容器子机（旧扁平 arm 在
        // `GEN_FLAGS.leaf_seq_` 关闭时继续生效）。
        if let Some(machine) = seq_machines
            .iter()
            .find(|machine| machine.field_index_ == field_index)
        {
            arms.push(build_seq_machine_dispatch_arm_(machine, state_ident));
            continue;
        }
        let arm = match field.wire {
            WireShape::Leaf(kind) | WireShape::WrappedLeaf { kind, .. } => {
                let kind_tokens = kind.token_kind();
                quote! {
                    #field_index => {
                        self.state_ = #state_ident::Value(#field_index);
                        ::core::result::Result::Ok(
                            DecodeAction::NeedValue { kind: #kind_tokens },
                        )
                    }
                }
            }
            WireShape::WrappedBorrowedLeaf { elem, .. } => {
                let kind_tokens = elem.leaf_kind_().token_kind();
                quote! {
                    #field_index => {
                        self.state_ = #state_ident::Value(#field_index);
                        ::core::result::Result::Ok(
                            DecodeAction::NeedValue { kind: #kind_tokens },
                        )
                    }
                }
            }
            WireShape::VecLeaf { .. } | WireShape::VecBorrowedLeaf { .. } => {
                if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                        }
                    }
                } else {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                        }
                    }
                }
            }
            WireShape::OwnedSlice { kind, .. } => {
                if kind == LeafKind::Bytes {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::OwnedBytes(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedValue {
                                kind: ::abs_denco::message::TokenKind::Bytes,
                            })
                        }
                    }
                } else if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                        }
                    }
                } else {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                        }
                    }
                }
            }
            WireShape::ArrayLeaf { .. }
            | WireShape::ArrayUser { .. }
            | WireShape::ArrayBorrowedLeaf { .. } => {
                if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::ArrayBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                        }
                    }
                } else {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::ArrayBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                        }
                    }
                }
            }
            WireShape::OwnedSliceUser { .. } => {
                if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                        }
                    }
                } else {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                        }
                    }
                }
            }
            WireShape::BorrowedStr => quote! {
                #field_index => {
                    self.state_ = #state_ident::Value(#field_index);
                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                        kind: ::abs_denco::message::TokenKind::String,
                    })
                }
            },
            WireShape::BorrowedBytes { .. } => quote! {
                #field_index => {
                    self.state_ = #state_ident::Value(#field_index);
                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                        kind: ::abs_denco::message::TokenKind::Bytes,
                    })
                }
            },
            WireShape::BorrowedSliceLeaf { .. } => {
                if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                        }
                    }
                } else {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                        }
                    }
                }
            }
            WireShape::SliceUser { .. } => {
                // P3-5a：用户类型元素借用切片解码（复用 `SeqUser` 状态与
                // `Vec<Inner, A>` 子机），字段位置与 leaf 借用切片同形。
                if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                        }
                    }
                } else {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                        }
                    }
                }
            }
            WireShape::VecUser { .. } => {
                if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                        }
                    }
                } else {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                        }
                    }
                }
            }
            WireShape::VecMap { .. } => {
                if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                        }
                    }
                } else {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                        }
                    }
                }
            }
            WireShape::NestedSeq { .. } => {
                if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                        }
                    }
                } else {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                        }
                    }
                }
            }
            WireShape::MapLeaf { .. }
            | WireShape::MapUser { .. }
            | WireShape::MapNestedSeq { .. } => {
                if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::MapBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedMapBeginOrNull)
                        }
                    }
                } else {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::MapBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedMapBegin)
                        }
                    }
                }
            }
            WireShape::UserType | WireShape::WrappedUser { .. } => {
                match child_field_slots
                    .iter()
                    .find(|(field_index_of_child, _, _)| *field_index_of_child == field_index)
                {
                    Some((_, child_slot, optional)) => {
                        if *optional {
                            quote! {
                                #field_index => {
                                    self.state_ = #state_ident::ChildOpt(#field_index);
                                    match self.#child_slot.as_ref() {
                                        ::core::option::Option::Some(__child) => {
                                            ::core::result::Result::Ok(
                                                __child.start().or_null(),
                                            )
                                        }
                                        ::core::option::Option::None => {
                                            ::core::result::Result::Err(
                                                TrMessageError::UnexpectedToken,
                                            )
                                        }
                                    }
                                }
                            }
                        } else {
                            quote! {
                                #field_index => {
                                    self.state_ = #state_ident::Child(#field_index);
                                    match self.#child_slot.as_ref() {
                                        ::core::option::Option::Some(__child) => {
                                            ::core::result::Result::Ok(__child.start())
                                        }
                                        ::core::option::Option::None => {
                                            ::core::result::Result::Err(
                                                TrMessageError::UnexpectedToken,
                                            )
                                        }
                                    }
                                }
                            }
                        }
                    }
                    None => quote! {
                        #field_index => {
                            ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                        }
                    },
                }
            }
        };
        arms.push(arm);
    }
    arms
}

/// 生成把 `ValueRef` 即时拷贝进 arena 并落进借用 leaf 槽的语句。
///
/// 只处理 `&'a str` / `&'a [u8]` / `&'a mut [u8]`；`&'a [T]`（非 u8）走借用切片
/// 累积路径（`build_borrowed_slice_*`）。拷贝用 `abs_denco::message::copy_*_in`
/// 安全 helper；`A: 'l` 约束由入口/trait impl 的 where 子句提供。
fn build_borrowed_leaf_store_(
    field: &FieldSchema,
    slot: &Ident,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    let allocator = alloc_ctx
        .borrowed_allocator_kind_()
        .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
    let alloc_expr = allocator.alloc_value_self_();
    let (variant, value_expr) = match field.wire {
        WireShape::BorrowedStr => (
            quote! { ::abs_denco::message::ValueRef::String },
            quote! { ::abs_denco::message::copy_str_in(__payload, #alloc_expr) },
        ),
        WireShape::BorrowedBytes { mutable: true } => (
            quote! { ::abs_denco::message::ValueRef::Bytes },
            quote! {
                ::abs_denco::message::copy_slice_mut_in::<u8, _>(__payload, #alloc_expr)
            },
        ),
        WireShape::BorrowedBytes { mutable: false } => (
            quote! { ::abs_denco::message::ValueRef::Bytes },
            quote! { ::abs_denco::message::copy_bytes_in(__payload, #alloc_expr) },
        ),
        _ => unreachable!("build_borrowed_leaf_store_ 只处理借用 leaf（str / bytes）"),
    };
    if field.presence == Presence::Optional {
        quote! {
            self.#slot = match value {
                ::abs_denco::message::ValueRef::Null => {
                    ::core::option::Option::Some(::core::option::Option::None)
                }
                #variant(__payload) => ::core::option::Option::Some(
                    ::core::option::Option::Some(#value_expr),
                ),
                _ => {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
            };
        }
    } else {
        quote! {
            self.#slot = match value {
                #variant(__payload) => {
                    ::core::option::Option::Some(#value_expr)
                }
                _ => {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
            };
        }
    }
}

/// 生成「把 `ValueRef` 载荷即时拷贝进 arena」的 `(Variant, 表达式)`。
///
/// P3-5b：容器元素 / 数组元素 / 包装内部的借用 leaf 共用本 helper；返回值用于
/// 构造 `ValueRef` 的 match 变体与拷贝表达式（`copy_str_in` / `copy_bytes_in` /
/// `copy_slice_mut_in`）。调用方保证类型含恰 1 个 allocator 参数（arena）。
fn borrowed_leaf_value_expr_(
    elem: BorrowedLeaf,
    payload: TokenStream2,
    alloc_ctx: &AllocContext,
) -> (TokenStream2, TokenStream2) {
    let allocator = alloc_ctx
        .borrowed_allocator_kind_()
        .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
    let alloc_expr = allocator.alloc_value_self_();
    match elem {
        BorrowedLeaf::Str => (
            quote! { ::abs_denco::message::ValueRef::String },
            quote! { ::abs_denco::message::copy_str_in(#payload, #alloc_expr) },
        ),
        BorrowedLeaf::Bytes { mutable: true } => (
            quote! { ::abs_denco::message::ValueRef::Bytes },
            quote! {
                ::abs_denco::message::copy_slice_mut_in::<u8, _>(#payload, #alloc_expr)
            },
        ),
        BorrowedLeaf::Bytes { mutable: false } => (
            quote! { ::abs_denco::message::ValueRef::Bytes },
            quote! { ::abs_denco::message::copy_bytes_in(#payload, #alloc_expr) },
        ),
    }
}

/// 生成「把借用 leaf payload 即时拷贝进 arena 并落入 `Option<槽>`」的语句。
///
/// 用于 enum payload 元素（newtype / tuple 元素）——payload 位置没有字段
/// presence 语义，一律必填；struct variant 字段走 [`build_borrowed_leaf_store_`]
/// 以保留 `Option` 语义。
fn borrowed_leaf_payload_store_expr_(
    elem: BorrowedLeaf,
    slot: &Ident,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    let (variant, value_expr) = borrowed_leaf_value_expr_(elem, quote! { __payload }, alloc_ctx);
    quote! {
        self.#slot = match value {
            #variant(__payload) => ::core::option::Option::Some(#value_expr),
            _ => {
                return ::core::result::Result::Err(TrMessageError::WrongType);
            }
        };
    }
}

/// 数组元素值的构造表达式：元素声明类型是借用引用时用 arena 拷贝（P3-5b），
/// 否则沿用 owned leaf 构造（`leaf_value_expr_`）。
fn array_elem_value_expr_(
    kind: LeafKind,
    elem_ty: &Type,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    if let Type::Reference(_) = crate::schema_::strip_option_ty_(elem_ty) {
        let borrowed = match kind {
            LeafKind::String => BorrowedLeaf::Str,
            LeafKind::Bytes => BorrowedLeaf::Bytes {
                mutable: crate::schema_::borrowed_mutable_(elem_ty),
            },
            _ => unreachable!("借用元素只能是 str / bytes"),
        };
        let (_, value_expr) = borrowed_leaf_value_expr_(borrowed, quote! { __payload }, alloc_ctx);
        return value_expr;
    }
    leaf_value_expr_(kind, elem_ty, quote! { __payload }, alloc_ctx)
}

/// 生成叶子值解码分支：校验 kind、把 `ValueRef` 转成字段类型并落槽。
fn build_value_arms_(
    fields: &[FieldSchema],
    slot_idents: &[zyn::proc_macro2::Ident],
    state_ident: &zyn::proc_macro2::Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for (field, slot) in fields.iter().zip(slot_idents) {
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        if matches!(
            field.wire,
            WireShape::BorrowedStr | WireShape::BorrowedBytes { .. }
        ) {
            let store = build_borrowed_leaf_store_(field, slot, alloc_ctx);
            arms.push(quote! {
                #field_index => {
                    #store
                    self.state_ = #state_ident::Fields;
                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                }
            });
            continue;
        }
        if let WireShape::WrappedBorrowedLeaf { container, elem } = field.wire {
            // P3-5b：包装内部是借用 leaf——先把内部值即时拷贝进 arena，再由
            // 包装容器自身的 allocator 装箱（`Box<&'a str>` 的包装 allocator 与
            // arena allocator 相互独立）。
            let kind_tokens = elem.leaf_kind_().token_kind();
            let (variant, value_expr) =
                borrowed_leaf_value_expr_(elem, quote! { __payload }, alloc_ctx);
            let wrap_expr = container.wrap_expr_(quote! { __inner_value }, &field.allocator);
            let optional = field.presence == Presence::Optional;
            let store = if optional {
                quote! {
                    self.#slot = match value {
                        ::abs_denco::message::ValueRef::Null => {
                            ::core::option::Option::Some(::core::option::Option::None)
                        }
                        #variant(__payload) => {
                            let __inner_value = #value_expr;
                            ::core::option::Option::Some(
                                ::core::option::Option::Some(#wrap_expr),
                            )
                        }
                        _ => {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                    };
                }
            } else {
                quote! {
                    self.#slot = match value {
                        #variant(__payload) => {
                            let __inner_value = #value_expr;
                            ::core::option::Option::Some(#wrap_expr)
                        }
                        _ => {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                    };
                }
            };
            let _ = kind_tokens;
            arms.push(quote! {
                #field_index => {
                    #store
                    self.state_ = #state_ident::Fields;
                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                }
            });
            continue;
        }
        let (kind, wrapper) = match field.wire {
            WireShape::Leaf(kind) => (kind, None),
            WireShape::WrappedLeaf { container, kind } => (kind, Some(container)),
            _ => continue,
        };
        let kind_tokens = kind.token_kind();
        let optional = field.presence == Presence::Optional;
        let leaf_ty = crate::schema_::strip_option_ty_(&field.ty);
        let leaf_store =
            build_leaf_store_(kind, slot, optional, &field.allocator, leaf_ty, alloc_ctx);
        let store = match wrapper {
            None => leaf_store,
            Some(container) => {
                // 包装容器的 allocator 是包装自身的（`Box<T, A>` 的 `A`）；
                // 内层 leaf 的 wire 表示由 `convert` 先转成目标类型。
                let wrap_expr = container.wrap_expr_(quote! { __value }, &field.allocator);
                let inner_ty = crate::schema_::wrapper_inner_ty_(&field.ty);
                let value_expr = leaf_value_expr_(kind, &inner_ty, quote! { __payload }, alloc_ctx);
                let convert = if kind == LeafKind::Unit {
                    quote! {
                        match value {
                            ::abs_denco::message::ValueRef::Null => (),
                            _ => {
                                return ::core::result::Result::Err(
                                    TrMessageError::WrongType,
                                );
                            }
                        }
                    }
                } else {
                    let variant = kind.value_variant();
                    quote! {
                        match value {
                            #variant(__payload) => {
                                #value_expr
                            }
                            _ => {
                                return ::core::result::Result::Err(
                                    TrMessageError::WrongType,
                                );
                            }
                        }
                    }
                };
                if optional && kind != LeafKind::Unit {
                    let variant = kind.value_variant();
                    quote! {
                        self.#slot = match value {
                            ::abs_denco::message::ValueRef::Null => {
                                ::core::option::Option::Some(
                                    ::core::option::Option::None,
                                )
                            }
                            #variant(__payload) => {
                                let __value = #value_expr;
                                ::core::option::Option::Some(
                                    ::core::option::Option::Some(#wrap_expr),
                                )
                            }
                            _ => {
                                return ::core::result::Result::Err(
                                    TrMessageError::WrongType,
                                );
                            }
                        };
                    }
                } else if optional {
                    // `Option<Box<()>>` / `Option<Rc<()>>`：wire 只有 null，
                    // 无法区分 `Some(())` 与 `None`，按 None 处理。
                    quote! {
                        self.#slot = match value {
                            ::abs_denco::message::ValueRef::Null => {
                                ::core::option::Option::Some(
                                    ::core::option::Option::None,
                                )
                            }
                            _ => {
                                return ::core::result::Result::Err(
                                    TrMessageError::WrongType,
                                );
                            }
                        };
                    }
                } else {
                    quote! {
                        let __value = #convert;
                        self.#slot = ::core::option::Option::Some(#wrap_expr);
                    }
                }
            }
        };
        arms.push(quote! {
            #field_index => {
                if kind != #kind_tokens {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
                #store
                self.state_ = #state_ident::Fields;
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    arms
}

/// 生成叶子值构造表达式：`ValueRef` 载荷 → 字段/元素声明类型。
///
/// 只有 `String` 且声明类型自带 allocator 实参时才改走 provider
/// （`<Ty>::from_str_in(payload, alloc)`），其余情况保持 `Into::into`：
///
/// - `abs_str::String<A>`（声明参数）→ 经隐藏 provider 取 `A`，不再依赖
///   `String<A>: From<&str>` 隐含的 `A: Default`；
/// - `abs_str::String<Global>` / 具体 allocator → 用该类型的 `Default` 实现取值；
/// - `std::string::String`（无 allocator 实参）→ 保持 `Into::into`。
fn leaf_value_expr_(
    kind: LeafKind,
    leaf_ty: &Type,
    payload: TokenStream2,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    let leaf_ty = crate::schema_::strip_option_ty_(leaf_ty);
    let allocator = alloc_ctx.leaf_allocator_(leaf_ty);
    if kind == LeafKind::String && !allocator.is_none_() {
        let alloc = allocator.alloc_value_self_();
        return quote! { <#leaf_ty>::from_str_in(#payload, #alloc) };
    }
    quote! { ::core::convert::Into::into(#payload) }
}

/// 生成把 `value: ValueRef` 落进叶子槽的语句。
///
/// `allocator` 是容器/包装容器自身的 allocator（`Vec<u8, A>` / `Box<T, A>` 的
/// `A`），只有 Bytes（`Vec<u8, A>`）分支使用；`leaf_ty` 是字段/元素声明类型，
/// 供 `String<A>` 的 provider 构造判断使用。
pub(crate) fn build_leaf_store_(
    kind: LeafKind,
    slot: &Ident,
    optional: bool,
    allocator: &AllocatorKind,
    leaf_ty: &Type,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    let variant = kind.value_variant();
    if kind == LeafKind::Bytes {
        let alloc_expr = allocator.alloc_value_self_();
        let build = quote! {
            let mut __bytes = ::abs_denco::allocator::Vec::new_in(#alloc_expr);
            __bytes.extend_from_slice(__payload);
            __bytes
        };
        if optional {
            return quote! {
                self.#slot = match value {
                    ::abs_denco::message::ValueRef::Null => {
                        ::core::option::Option::Some(::core::option::Option::None)
                    }
                    ::abs_denco::message::ValueRef::Bytes(__payload) => {
                        ::core::option::Option::Some(::core::option::Option::Some({
                            #build
                        }))
                    }
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                };
            };
        }
        return quote! {
            self.#slot = match value {
                ::abs_denco::message::ValueRef::Bytes(__payload) => {
                    ::core::option::Option::Some({ #build })
                }
                _ => {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
            };
        };
    }
    if kind == LeafKind::Unit {
        if optional {
            return quote! {
                self.#slot = match value {
                    ::abs_denco::message::ValueRef::Null => {
                        ::core::option::Option::Some(::core::option::Option::None)
                    }
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                };
            };
        }
        return quote! {
            self.#slot = match value {
                ::abs_denco::message::ValueRef::Null => {
                    ::core::option::Option::Some(())
                }
                _ => {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
            };
        };
    }
    let value_expr = leaf_value_expr_(kind, leaf_ty, quote! { __payload }, alloc_ctx);
    if optional {
        return quote! {
            self.#slot = match value {
                ::abs_denco::message::ValueRef::Null => {
                    ::core::option::Option::Some(::core::option::Option::None)
                }
                #variant(__payload) => ::core::option::Option::Some(
                    ::core::option::Option::Some(#value_expr),
                ),
                _ => {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
            };
        };
    }
    quote! {
        self.#slot = match value {
            #variant(__payload) => {
                ::core::option::Option::Some(#value_expr)
            }
            _ => {
                return ::core::result::Result::Err(TrMessageError::WrongType);
            }
        };
    }
}

/// 序列头分支：按字段分配元素缓冲并请求首元素。
fn build_seq_begin_arms_(
    fields: &[FieldSchema],
    slot_idents: &[zyn::proc_macro2::Ident],
    state_ident: &zyn::proc_macro2::Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for (field, slot) in fields.iter().zip(slot_idents) {
        let (container, kind_tokens, elem_optional) = match field.wire {
            WireShape::VecLeaf {
                container,
                kind,
                elem_optional,
            } => (container, kind.token_kind(), elem_optional),
            // P3-5b：容器元素是借用 leaf，wire 与 owned 元素一致。
            WireShape::VecBorrowedLeaf {
                container,
                elem,
                elem_optional,
            } => (container, elem.leaf_kind_().token_kind(), elem_optional),
            _ => continue,
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let optional = field.presence == Presence::Optional;
        let new_expr = container.new_expr_(&field.allocator);
        let alloc = if optional {
            quote! {
                self.#slot = ::core::option::Option::Some(
                    ::core::option::Option::Some(#new_expr),
                );
            }
        } else {
            quote! {
                self.#slot = ::core::option::Option::Some(#new_expr);
            }
        };
        arms.push(quote! {
            #field_index => {
                #alloc
                self.state_ = #state_ident::SeqElem(#field_index);
                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                    elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                    allow_null: #elem_optional,
                })
            }
        });
    }
    arms
}

/// 序列位置的显式 null 分支（容器型 `Option<Vec<T>>` 的 None）。
fn build_seq_null_arms_(
    fields: &[FieldSchema],
    slot_idents: &[zyn::proc_macro2::Ident],
    state_ident: &zyn::proc_macro2::Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for (field, slot) in fields.iter().zip(slot_idents) {
        if field.presence != Presence::Optional {
            continue;
        }
        let is_seq_wire = match field.wire {
            WireShape::VecLeaf { .. } | WireShape::VecBorrowedLeaf { .. } => true,
            WireShape::OwnedSlice { kind, .. } => kind != LeafKind::Bytes,
            WireShape::OwnedSliceUser { .. } => true,
            _ => false,
        };
        if !is_seq_wire {
            continue;
        }
        let field_index = field.index;
        arms.push(quote! {
            #field_index => {
                self.#slot = ::core::option::Option::Some(::core::option::Option::None);
                self.state_ = #state_ident::Fields;
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    arms
}

/// 序列元素值分支：把元素推入字段缓冲。
fn build_seq_value_arms_(
    fields: &[FieldSchema],
    slot_idents: &[zyn::proc_macro2::Ident],
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for (field, slot) in fields.iter().zip(slot_idents) {
        let (container, kind, elem_optional, borrowed) = match field.wire {
            WireShape::VecLeaf {
                container,
                kind,
                elem_optional,
            } => (container, kind, elem_optional, None),
            // P3-5b：容器元素是借用 leaf，元素值即时拷贝进 arena。
            WireShape::VecBorrowedLeaf {
                container,
                elem,
                elem_optional,
            } => (container, elem.leaf_kind_(), elem_optional, Some(elem)),
            _ => continue,
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let kind_tokens = kind.token_kind();
        let optional = field.presence == Presence::Optional;
        let variant = kind.value_variant();
        let value_expr = match borrowed {
            Some(borrowed) => {
                borrowed_leaf_value_expr_(borrowed, quote! { __payload }, alloc_ctx).1
            }
            None => leaf_value_expr_(
                kind,
                &crate::schema_::sequence_elem_decl_ty_(&field.ty),
                quote! { __payload },
                alloc_ctx,
            ),
        };
        let push_pattern = if optional {
            quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
        } else {
            quote! { ::core::option::Option::Some(__vec) }
        };
        let element = if kind == LeafKind::Unit {
            if elem_optional {
                quote! {
                    let __element = match value {
                        ::abs_denco::message::ValueRef::Null => {
                            ::core::option::Option::None
                        }
                        _ => {
                            return ::core::result::Result::Err(
                                TrMessageError::WrongType,
                            );
                        }
                    };
                }
            } else {
                quote! {
                    let __element = match value {
                        ::abs_denco::message::ValueRef::Null => (),
                        _ => {
                            return ::core::result::Result::Err(
                                TrMessageError::WrongType,
                            );
                        }
                    };
                }
            }
        } else if elem_optional {
            quote! {
                let __element = match value {
                    ::abs_denco::message::ValueRef::Null => ::core::option::Option::None,
                    #variant(__payload) => ::core::option::Option::Some(
                        #value_expr,
                    ),
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                };
            }
        } else {
            quote! {
                let __element = match value {
                    #variant(__payload) => #value_expr,
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                };
            }
        };
        let push_stmt = container.push_stmt_(quote! { __vec }, quote! { __element });
        arms.push(quote! {
            #field_index => {
                if kind != #kind_tokens {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
                #element
                match self.#slot.as_mut() {
                    #push_pattern => {
                        #push_stmt
                    }
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
                    }
                }
                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                    elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                    allow_null: #elem_optional,
                })
            }
        });
    }
    arms
}

/// 序列结束分支：回到字段循环。
fn build_seq_end_arms_(
    fields: &[FieldSchema],
    state_ident: &zyn::proc_macro2::Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped
            || !matches!(
                field.wire,
                WireShape::VecLeaf { .. } | WireShape::VecBorrowedLeaf { .. }
            )
        {
            continue;
        }
        let field_index = field.index;
        arms.push(quote! {
            #field_index => {
                self.state_ = #state_ident::Fields;
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    arms
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// enum（阶段 D-②）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// enum 的嵌套子 parser 槽信息。
struct EnumChildDec {
    context: EnumChildContext,
    slot_ident: Ident,
    generic_ident: Ident,
    user_ty: Type,
}

/// enum 嵌套子机的所属位置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnumChildContext {
    /// newtype variant 的 payload。
    Newtype(usize),
    /// tuple variant 的第 `element` 个元素。
    Tuple(usize, usize),
    /// struct variant 的字段。
    StructField(usize, usize),
}

/// enum payload 元素位置（供各收集器统一遍历）。
struct EnumPayloadSite<'a> {
    context: EnumChildContext,
    ty: &'a Type,
    wire: &'a WireShape,
    allocator: &'a AllocatorKind,
    /// 递归 wire 树（batch 7 的容器子机从该树生成）。
    node: &'a crate::wire_::Node,
    /// struct variant 字段是 `Option<...>`（newtype/tuple payload 元素不允许
    /// `Option`，见 `enum_schema_` 的校验）。
    optional: bool,
}

/// 收集 enum 所有 payload 元素位置（newtype payload、tuple 元素、struct 字段）。
fn enum_payload_sites_(enum_schema: &EnumSchema) -> Vec<EnumPayloadSite<'_>> {
    let mut sites: Vec<EnumPayloadSite<'_>> = Vec::new();
    for (variant_index, variant) in enum_schema.variants.iter().enumerate() {
        match &variant.shape {
            VariantShape::Unit => {}
            VariantShape::Newtype(element) => sites.push(EnumPayloadSite {
                context: EnumChildContext::Newtype(variant_index),
                ty: &element.ty,
                wire: &element.wire,
                allocator: &element.allocator,
                node: &element.node,
                optional: false,
            }),
            VariantShape::Tuple(elements) => {
                for (element_index, element) in elements.iter().enumerate() {
                    sites.push(EnumPayloadSite {
                        context: EnumChildContext::Tuple(variant_index, element_index),
                        ty: &element.ty,
                        wire: &element.wire,
                        allocator: &element.allocator,
                        node: &element.node,
                        optional: false,
                    });
                }
            }
            VariantShape::Struct(struct_schema) => {
                for field in &struct_schema.fields {
                    if field.presence == Presence::Skipped {
                        continue;
                    }
                    sites.push(EnumPayloadSite {
                        context: EnumChildContext::StructField(variant_index, field.index),
                        ty: &field.ty,
                        wire: &field.wire,
                        allocator: &field.allocator,
                        node: &field.node,
                        optional: field.presence == Presence::Optional,
                    });
                }
            }
        }
    }
    sites
}

/// enum 的 struct variant 字段是否为「可选自由 map」：可选 map 的槽直接存内层
/// map，与 struct 字段的槽约定一致（见 `optional_map_slot_`）。
fn enum_payload_optional_map_slot_(field: &FieldSchema) -> bool {
    field.presence == Presence::Optional
        && matches!(
            field.wire,
            WireShape::MapLeaf { .. } | WireShape::MapUser { .. }
        )
}

/// enum payload 位置的容器槽标识（与 `expand_enum_decode_` 的槽声明一一对应）。
fn enum_payload_slot_ident_(context: EnumChildContext) -> Ident {
    match context {
        EnumChildContext::Newtype(variant) => format_ident!("__slot_newtype_{}_", variant),
        EnumChildContext::Tuple(variant, element) => {
            format_ident!("__slot_tuple_{}_{}_", variant, element)
        }
        EnumChildContext::StructField(variant, field) => {
            format_ident!("__slot_struct_{}_{}_", variant, field)
        }
    }
}

/// enum payload 位置序列容器（`Vec<T>`）的用户类型元素子机槽信息。
struct EnumPayloadVecUserDec {
    child_slot: Ident,
    factory_slot: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    user_ty: Type,
}

/// enum payload 位置的序列容器（`Vec<T>` / `VecDeque<T>` 等）子机槽信息。
struct EnumPayloadVecChildDec {
    context: EnumChildContext,
    /// 扁平序号（状态机按序号分发，避免按 context 重复状态变体）。
    ordinal: usize,
    container: crate::schema_::SeqContainerKind,
    /// 元素是 leaf 时的 kind（`Vec<Inner>` 为 `None`）。
    kind: Option<LeafKind>,
    /// 元素声明类型（leaf 元素时用于 `String<A>` 的 provider 构造）。
    elem_ty: Type,
    /// 元素类型是 `Option<...>`（元素位置接受显式 null）。
    elem_optional: bool,
    /// struct variant 字段是 `Option<Vec<...>>`。
    optional: bool,
    allocator: AllocatorKind,
    /// 元素是用户类型时的子机（leaf 元素为 `None`）。
    user: Option<EnumPayloadVecUserDec>,
    /// 借用切片序列（`&'a [T]` / `&'a mut [T]`，P3-5c/c2b）的累积信息；
    /// 普通 owned 序列为 `None`。
    borrowed: Option<EnumPayloadBorrowedSeqDec>,
}

/// enum payload 位置借用切片序列（`&'a [T]` / `&'a mut [T]`）的累积槽信息。
struct EnumPayloadBorrowedSeqDec {
    /// 累积缓冲槽（`Vec<T, A>`）。
    accum: Ident,
    /// 是否为 `&'a mut [T]`。
    mutable: bool,
}

/// 收集 enum payload 位置的序列容器（leaf 元素与用户类型元素）。
///
/// newtype payload 的 `Vec<leaf>` 仍走既有 `PayloadSeqBegin`/`PayloadSeqElem`
/// 状态（保持原实现），这里不收集；tuple 元素与 struct 字段的 leaf 序列走本
/// 状态机，用户类型元素在三种上下文都走本状态机。
fn enum_payload_vec_children_decode_(enum_schema: &EnumSchema) -> Vec<EnumPayloadVecChildDec> {
    let mut children: Vec<EnumPayloadVecChildDec> = Vec::new();
    for site in enum_payload_sites_(enum_schema) {
        let (container, kind, elem_optional, borrowed) = match site.wire {
            WireShape::VecLeaf {
                container,
                kind,
                elem_optional,
            } => {
                if matches!(site.context, EnumChildContext::Newtype(_))
                    || matches!(site.context, EnumChildContext::StructField(_, _))
                {
                    continue;
                }
                (*container, Some(*kind), *elem_optional, None)
            }
            WireShape::VecUser {
                container,
                elem_optional,
            } => (*container, None, *elem_optional, None),
            // P3-5c/c2b：tuple 元素是借用切片（leaf 元素）。
            WireShape::BorrowedSliceLeaf { kind, mutable } => {
                if !matches!(site.context, EnumChildContext::Tuple(_, _)) {
                    continue;
                }
                let accum = format_ident!("__borrowed_tuple_{}_", children.len());
                (
                    crate::schema_::SeqContainerKind::Vec,
                    Some(*kind),
                    false,
                    Some(EnumPayloadBorrowedSeqDec {
                        accum,
                        mutable: *mutable,
                    }),
                )
            }
            // P3-5c/c2c：借用切片（用户类型元素 `&'a [Inner]`，所有位置）——
            // 走统一序列状态机（每元素一个子机 + 借用累积 + SeqEnd leak）。
            WireShape::SliceUser { mutable } => {
                let accum = format_ident!("__borrowed_seq_{}_", children.len());
                (
                    crate::schema_::SeqContainerKind::Vec,
                    None,
                    false,
                    Some(EnumPayloadBorrowedSeqDec {
                        accum,
                        mutable: *mutable,
                    }),
                )
            }
            _ => continue,
        };
        let ordinal = children.len();
        let user = match site.wire {
            WireShape::VecUser { .. } => Some(EnumPayloadVecUserDec {
                child_slot: format_ident!("__child_pvec_{}_", ordinal),
                factory_slot: format_ident!("__child_pvec_factory_{}_", ordinal),
                generic_ident: format_ident!("__PVC{}", ordinal),
                factory_generic_ident: format_ident!("__PVF{}", ordinal),
                user_ty: crate::schema_::sequence_user_ty_(site.ty),
            }),
            // P3-5c/c2c：借用切片（用户类型元素）同样复用每元素子机槽。
            WireShape::SliceUser { .. } => Some(EnumPayloadVecUserDec {
                child_slot: format_ident!("__child_pvec_{}_", ordinal),
                factory_slot: format_ident!("__child_pvec_factory_{}_", ordinal),
                generic_ident: format_ident!("__PVC{}", ordinal),
                factory_generic_ident: format_ident!("__PVF{}", ordinal),
                user_ty: crate::schema_::borrowed_slice_elem_ty_(site.ty),
            }),
            _ => None,
        };
        let elem_ty = if borrowed.is_some() {
            crate::schema_::borrowed_slice_elem_ty_(site.ty)
        } else {
            crate::schema_::sequence_elem_decl_ty_(site.ty)
        };
        children.push(EnumPayloadVecChildDec {
            context: site.context,
            ordinal,
            container,
            kind,
            elem_ty,
            elem_optional,
            optional: site.optional,
            allocator: site.allocator.clone(),
            user,
            borrowed,
        });
    }
    children
}

/// 按 context 查序列容器子机的扁平序号。
fn enum_payload_vec_ordinal_(
    vec_children: &[EnumPayloadVecChildDec],
    context: EnumChildContext,
) -> Option<usize> {
    vec_children
        .iter()
        .find(|child| child.context == context)
        .map(|child| child.ordinal)
}

/// enum payload 位置 map 用户类型 value 的子机槽信息。
struct EnumPayloadMapUserDec {
    child_slot: Ident,
    factory_slot: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    user_ty: Type,
}

/// enum payload 位置的自由 map 容器信息。
struct EnumPayloadMapChildDec {
    context: EnumChildContext,
    /// 扁平序号（状态机按序号分发）。
    ordinal: usize,
    container: crate::schema_::MapContainerKind,
    key: LeafKind,
    /// `MapLeaf` 的 value kind；`MapUser` 为 `None`。
    value: Option<LeafKind>,
    /// `MapLeaf` 的 value 声明类型（`String<A>` 的 provider 构造用）。
    value_ty: Type,
    /// struct variant 字段是 `Option<map>`。
    optional: bool,
    /// key 的 Rust 类型（解析 entry 时落 key 槽用）。
    key_ty: Type,
    key_slot: Ident,
    /// `MapUser` 的 value 子机（`MapLeaf` 为 `None`）。
    user: Option<EnumPayloadMapUserDec>,
}

/// 收集 enum payload 位置的自由 map 容器。
fn enum_payload_map_children_decode_(enum_schema: &EnumSchema) -> Vec<EnumPayloadMapChildDec> {
    let mut children: Vec<EnumPayloadMapChildDec> = Vec::new();
    for site in enum_payload_sites_(enum_schema) {
        let (container, key, value) = match site.wire {
            WireShape::MapLeaf {
                container,
                key,
                value,
            } => (*container, *key, Some(*value)),
            WireShape::MapUser { container, key } => (*container, *key, None),
            _ => continue,
        };
        let ordinal = children.len();
        let user = match site.wire {
            WireShape::MapUser { .. } => Some(EnumPayloadMapUserDec {
                child_slot: format_ident!("__child_pmap_{}_", ordinal),
                factory_slot: format_ident!("__child_pmap_factory_{}_", ordinal),
                generic_ident: format_ident!("__PMC{}", ordinal),
                factory_generic_ident: format_ident!("__PMF{}", ordinal),
                user_ty: map_value_user_ty_(site.ty),
            }),
            _ => None,
        };
        children.push(EnumPayloadMapChildDec {
            context: site.context,
            ordinal,
            container,
            key,
            value,
            value_ty: crate::schema_::map_value_ty_(site.ty),
            optional: site.optional,
            key_ty: crate::schema_::map_key_ty_(site.ty),
            key_slot: format_ident!("__pkey_{}_", ordinal),
            user,
        });
    }
    children
}

/// 按 context 查 map 容器子机的扁平序号。
fn enum_payload_map_ordinal_(
    map_children: &[EnumPayloadMapChildDec],
    context: EnumChildContext,
) -> Option<usize> {
    map_children
        .iter()
        .find(|child| child.context == context)
        .map(|child| child.ordinal)
}

/// batch 7（`enum_payload_`）：enum payload 位置的容器子机接线信息。
///
/// payload 位置没有 `FieldKey` / `WriteFieldBegin` 协议，因此不复用 struct 的
/// `MachineSeqStart | MachineSeq` 状态，而是新增
/// `PayloadMachineStart` / `PayloadMachineActive` 两个 payload 专用状态：variant
/// 分发点构造子机并返回其 `start()` 动作，随后的 token 全部转发给子机，子机
/// `Done` 后 `finish()` 得到 payload 值写入既有 payload 槽，再执行位置相关的
/// 收尾代码（newtype → `UnionEnd`；tuple → 下一个元素/构造 tuple；struct 字段 →
/// 回 `StructFields` 继续请求字段）。
struct EnumPayloadMachineDec {
    /// 所属 payload 位置。
    context_: EnumChildContext,
    /// 扁平序号（状态机按序号分发）。
    ordinal_: usize,
    /// parser 槽 ident（`Option<机器类型>`）。
    machine_slot_: Ident,
    /// 机器类型 tokens。
    machine_ty_: TokenStream2,
    /// 机器定义 tokens。
    definitions_: Vec<TokenStream2>,
    /// 机器构造表达式（可在 parser 的 `&mut self` 方法内使用）。
    ctor_: TokenStream2,
    /// payload 输出槽 ident（与旧扁平路径共用同一批槽）。
    value_slot_: Ident,
    /// struct variant 字段是 `Option<容器>`（起始动作需 `or_null()`）。
    optional_: bool,
    /// 可选自由 map 槽约定：槽直接存内层 map（见 `enum_payload_optional_map_slot_`）。
    map_slot_: bool,
    /// 机器用户元素新增的泛型声明（非 wrapper-user 形态）。
    generics_: Vec<TokenStream2>,
    /// 上述泛型的 ident 顺序（注入 parser `impl<...>` 用）。
    generic_idents_: Vec<Ident>,
    /// 机器用户元素工厂槽（parser 字段 + `new_` 形参；wrapper-user 为 `None`）。
    factory_slot_: Option<Ident>,
    /// 工厂泛型 ident（`new_` 形参类型；wrapper-user 为 `None`）。
    factory_generic_: Option<Ident>,
    /// 传给 parser `new_` 的工厂实参（无捕获闭包；wrapper-user 为 `None`）。
    new_param_arg_: Option<TokenStream2>,
}

impl EnumPayloadMachineDec {
    /// 该 payload 位置在 parser 里的 payload 输出槽 ident。
    fn value_slot_(context: EnumChildContext) -> Ident {
        enum_payload_slot_ident_(context)
    }
}

/// payload 位置的 wire 形态是否由容器子机接管（batch 7 支持面）。
///
/// 只覆盖「计划内」形态：既有 payload 容器（`Vec` / 序列容器 / 自由 map /
/// 借用切片 / 定长数组 / owned 切片 / 单值包装）与 batch 7 新放开的用户元素
/// 数组 / owned 切片。语义未定项（payload `Option<...>`、map value 借用、借用
/// 容器 `Vec<&'a str>`）与嵌套序列 / map 序列仍由旧门禁拒绝。
fn enum_payload_machine_eligible_(site: &EnumPayloadSite<'_>) -> bool {
    match site.wire {
        WireShape::VecLeaf { .. }
        | WireShape::VecUser { .. }
        | WireShape::MapLeaf { .. }
        | WireShape::MapUser { .. }
        | WireShape::BorrowedSliceLeaf { .. }
        | WireShape::SliceUser { .. }
        | WireShape::ArrayLeaf { .. }
        | WireShape::ArrayUser { .. }
        | WireShape::OwnedSliceUser { .. } => true,
        WireShape::OwnedSlice { kind, .. } => *kind != LeafKind::Bytes,
        WireShape::WrappedLeaf { .. } | WireShape::WrappedUser { .. } => {
            // 字段位置 `Option<Box<T>>`（内部 leaf 形态）的 null 由 token 层发
            // `Value { kind, ValueRef::Null }`，`or_null()` 不覆盖 `NeedValue`，
            // 该组合继续走旧扁平路径（与 struct 字段一致）。
            !(site.optional
                && matches!(
                    site.wire,
                    WireShape::WrappedLeaf { .. } | WireShape::WrappedBorrowedLeaf { .. }
                ))
        }
        _ => false,
    }
}

/// 收集 enum payload 位置的容器子机（batch 7）。
///
/// 每个 payload 位置一台机器；用户元素复用/新造泛型对：
/// - `WrappedUser`（`Box<Inner>`）复用 `enum_children_decode_` 已收集的用户子机
///   泛型与槽（机器 ctor 的 factory 实参是 `Option<C>` 子机值，见 S2d 注意 4）；
/// - 其它用户元素（`Vec<Inner>` / `[Inner;N]` / `Box<[Inner]>` / map value 用户
///   类型 / 借用用户切片）新造 `__PMD{n}` / `__PMDF{n}` 泛型对与
///   `__pm_factory_{n}_` 工厂槽。
fn enum_payload_machines_decode_(
    enum_schema: &EnumSchema,
    children: &[EnumChildDec],
    alloc_ctx: &AllocContext,
    schema: &TypeSchema,
) -> Result<Vec<EnumPayloadMachineDec>> {
    let mut machines: Vec<EnumPayloadMachineDec> = Vec::new();
    let mut ordinal = 0usize;
    for site in enum_payload_sites_(enum_schema) {
        if !enum_payload_machine_eligible_(&site) {
            continue;
        }
        let machine_ordinal = machines.len();
        let context = site.context;
        // 用户元素泛型对：wrapper-user 复用既有子机泛型；其余新造。
        let mut generics: Vec<TokenStream2> = Vec::new();
        let mut generic_idents: Vec<Ident> = Vec::new();
        let mut factory_slot: Option<Ident> = None;
        let mut factory_generic: Option<Ident> = None;
        let mut factory_ctor_arg: Option<TokenStream2> = None;
        let mut new_param_arg: Option<TokenStream2> = None;
        let pair: Option<(Ident, Ident)> = match site.wire {
            WireShape::WrappedUser { .. } => {
                let child = children
                    .iter()
                    .find(|child| child.context == context)
                    .ok_or_else(|| {
                        Error::new_spanned(
                            site.ty,
                            "内部错误：包装用户 payload 缺少既有用户子机槽信息（batch 7 接线不一致）",
                        )
                    })?;
                let child_slot_ident = &child.slot_ident;
                factory_ctor_arg = Some(quote! { self.#child_slot_ident.take() });
                // wrapper-user 的机器 factory 形参是 `Option<C>` 子机值（由父机
                // 槽 `take()` 传入），不是 `new_` 的工厂闭包形参。
                new_param_arg = None;
                let child_ident = child.generic_ident.clone();
                Some((child_ident.clone(), child_ident))
            }
            WireShape::VecUser { .. }
            | WireShape::SliceUser { .. }
            | WireShape::ArrayUser { .. }
            | WireShape::OwnedSliceUser { .. }
            | WireShape::MapUser { .. } => {
                let user_ty = match site.wire {
                    WireShape::MapUser { .. } => map_value_user_ty_(site.ty),
                    _ => crate::schema_::seq_user_elem_ty_(site.ty),
                };
                let pair_ident = format_ident!("__PMD{}", machine_ordinal);
                let factory_ident = format_ident!("__PMDF{}", machine_ordinal);
                generics.push(quote! {
                    #pair_ident: ::abs_denco::message::TrMessageDecoder<Output = #user_ty>
                });
                generics.push(child_factory_generic_param_(
                    &factory_ident,
                    &pair_ident,
                    &user_ty,
                    alloc_ctx,
                ));
                let slot = format_ident!("__pm_factory_{}_", machine_ordinal);
                let user_ty_for_ctor = user_ty.clone();
                factory_slot = Some(slot.clone());
                factory_generic = Some(factory_ident.clone());
                factory_ctor_arg = Some(quote! { self.#slot });
                new_param_arg = Some(child_factory_expr_(&user_ty_for_ctor, alloc_ctx));
                generic_idents.push(pair_ident.clone());
                generic_idents.push(factory_ident.clone());
                Some((pair_ident, factory_ident))
            }
            _ => None,
        };
        let ctx = crate::dec_machine_::DecMachineCtx {
            owner_ident_: &schema.ident,
            tag_width_: schema.tag_width.tokens(),
            alloc_ctx_: alloc_ctx,
            user_pair_names_: pair.as_ref().map(|(child, factory)| (child, factory)),
        };
        let tokens =
            crate::dec_machine_::emit_dec_machines_(site.node, site.ty, &mut ordinal, &ctx)?;
        let mut ctor_provider = quote! { () };
        let mut ctor_child_provider = quote! { () };
        let ctor_factory = factory_ctor_arg.clone().unwrap_or_else(|| quote! { () });
        if let Some(index) = tokens.provider_index_() {
            let field_ident = schema_::provider_field_ident_(index);
            ctor_provider = quote! { self.#field_ident.clone() };
        }
        if let Some(index) = tokens.child_provider_index_() {
            let field_ident = schema_::provider_field_ident_(index);
            ctor_child_provider = quote! { self.#field_ident.clone() };
        }
        let ctor = tokens.machine_ctor_expr_(&crate::dec_machine_::DecMachineCtorArgs {
            config_: quote! { self.config_ },
            provider_: ctor_provider,
            child_provider_: ctor_child_provider,
            factory_: ctor_factory,
        });
        machines.push(EnumPayloadMachineDec {
            context_: context,
            ordinal_: machine_ordinal,
            machine_slot_: format_ident!("__pm_machine_{}_", machine_ordinal),
            machine_ty_: tokens.machine_ty_tokens_(),
            definitions_: tokens.definitions_().to_vec(),
            ctor_: ctor,
            value_slot_: EnumPayloadMachineDec::value_slot_(context),
            optional_: site.optional,
            map_slot_: site.optional
                && matches!(
                    site.wire,
                    WireShape::MapLeaf { .. } | WireShape::MapUser { .. }
                ),
            generics_: generics,
            generic_idents_: generic_idents,
            factory_slot_: factory_slot,
            factory_generic_: factory_generic,
            new_param_arg_: new_param_arg,
        });
    }
    Ok(machines)
}

/// 按 context 查 payload 容器子机。
fn enum_payload_machine_for_(
    machines: &[EnumPayloadMachineDec],
    context: EnumChildContext,
) -> Option<&EnumPayloadMachineDec> {
    machines.iter().find(|machine| machine.context_ == context)
}

/// 生成「构造 payload 子机并返回其 start 动作」的代码块（以 `return` 结束）。
fn build_enum_payload_machine_start_block_(
    machine: &EnumPayloadMachineDec,
    state_ident: &Ident,
) -> TokenStream2 {
    let ordinal = machine.ordinal_;
    let machine_slot = &machine.machine_slot_;
    let ctor = &machine.ctor_;
    let start = if machine.optional_ {
        quote! {
            ::abs_denco::message::DecodeAction::or_null(
                ::abs_denco::message::TrMessageDecoder::start(&__machine),
            )
        }
    } else {
        quote! { ::abs_denco::message::TrMessageDecoder::start(&__machine) }
    };
    quote! {
        let __machine = #ctor;
        let __start = #start;
        self.#machine_slot = ::core::option::Option::Some(__machine);
        self.state_ = #state_ident::PayloadMachineStart(#ordinal);
        return ::core::result::Result::Ok(__start);
    }
}

/// 生成 payload 子机的事件转发 arm（`Done` → 填槽 + 位置收尾代码）。
fn build_enum_payload_machine_forward_arm_(
    machine: &EnumPayloadMachineDec,
    state_ident: &Ident,
    fill: TokenStream2,
) -> TokenStream2 {
    let ordinal = machine.ordinal_;
    let machine_slot = &machine.machine_slot_;
    quote! {
        #ordinal => {
            let __action = match self.#machine_slot.as_mut() {
                ::core::option::Option::Some(__machine) => {
                    ::abs_denco::message::TrMessageDecoder::on_event(__machine, __event)?
                }
                ::core::option::Option::None => {
                    return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
                }
            };
            if matches!(__action, DecodeAction::Done) {
                let Some(__machine) = self.#machine_slot.take() else {
                    return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
                };
                let __output =
                    match ::abs_denco::message::TrMessageDecoder::finish(__machine) {
                        ::core::result::Result::Ok(__output) => __output,
                        ::core::result::Result::Err(_) => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                #fill
            } else {
                self.state_ = #state_ident::PayloadMachineActive(#ordinal);
                ::core::result::Result::Ok(__action)
            }
        }
    }
}

/// 生成可选 struct variant 字段的机器 null arm（`None` → 槽清空/写 `None`）。
fn build_enum_payload_machine_null_arm_(
    machine: &EnumPayloadMachineDec,
    variant_index: usize,
    state_ident: &Ident,
) -> TokenStream2 {
    let ordinal = machine.ordinal_;
    let machine_slot = &machine.machine_slot_;
    let value_slot = &machine.value_slot_;
    let null_value = if machine.map_slot_ {
        quote! { ::core::option::Option::None }
    } else {
        quote! { ::core::option::Option::Some(::core::option::Option::None) }
    };
    quote! {
        #ordinal => {
            let _ = self.#machine_slot.take();
            self.#value_slot = #null_value;
            self.state_ = #state_ident::StructFields(#variant_index);
            ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
        }
    }
}

/// 收集 enum 各 variant 里的嵌套用户类型 payload（含 `Box<T>` 等单值包装容器）。
///
/// `enum_payload` 打开（batch 7）时，用户元素数组 / owned 切片改由容器子机接管，
/// 不再在收集阶段报宏期错误；其余形态的门禁保持不变。
fn enum_children_decode_(
    enum_schema: &EnumSchema,
    enum_payload: bool,
) -> Result<Vec<EnumChildDec>> {
    let mut children: Vec<EnumChildDec> = Vec::new();
    for site in enum_payload_sites_(enum_schema) {
        let user_ty = match site.wire {
            WireShape::UserType => schema_::inner_user_ty_(site.ty),
            WireShape::WrappedUser { .. } => crate::schema_::wrapper_inner_ty_(site.ty),
            // batch 7：用户元素数组 / owned 切片改由容器子机接管（`enum_payload_`
            // 打开时不再在收集阶段报宏期错误）。
            WireShape::ArrayUser { .. } | WireShape::OwnedSliceUser { .. } if enum_payload => {
                continue;
            }
            WireShape::ArrayUser { .. }
            | WireShape::OwnedSliceUser { .. }
            | WireShape::NestedSeq { .. }
            | WireShape::VecMap { .. }
            | WireShape::VecBorrowedLeaf { .. }
            | WireShape::ArrayBorrowedLeaf { .. }
            | WireShape::WrappedBorrowedLeaf { .. }
            | WireShape::MapNestedSeq { .. } => {
                return Err(Error::new_spanned(
                    site.ty,
                    "denco derive 暂不支持 enum payload 的嵌套序列 / map 序列容器（当前 payload 容器支持 Vec/序列容器、自由 map、Box/Rc/Arc 包装、定长数组 / owned 切片与借用切片）",
                ));
            }
            WireShape::Leaf(_)
            | WireShape::VecLeaf { .. }
            | WireShape::VecUser { .. }
            | WireShape::MapLeaf { .. }
            | WireShape::MapUser { .. }
            | WireShape::BorrowedStr
            | WireShape::BorrowedBytes { .. }
            | WireShape::BorrowedSliceLeaf { .. }
            | WireShape::SliceUser { .. }
            | WireShape::ArrayLeaf { .. }
            | WireShape::OwnedSlice { .. }
            | WireShape::WrappedLeaf { .. } => continue,
        };
        let ordinal = children.len();
        children.push(EnumChildDec {
            context: site.context,
            slot_ident: format_ident!("__child_{}_", ordinal),
            generic_ident: format_ident!("__C{}", ordinal),
            user_ty,
        });
    }
    Ok(children)
}

/// 生成 enum 的 parser 状态机与 `denco_decoder` 入口。
fn expand_enum_decode_(schema: &TypeSchema, enum_schema: &EnumSchema) -> Result<TokenStream2> {
    let ident = &schema.ident;
    let decoder_ident = format_ident!("__DencoDecode{}", ident);
    let state_ident = format_ident!("__DencoDecode{}State", ident);
    let tag_width = schema.tag_width.tokens();
    let decoder_name = &schema.decoder_name;
    let self_ty = schema.self_ty_tokens_();
    let user_generic_args = schema.generic_args_();
    let alloc_ctx = AllocContext::new_(schema);
    let provider_allocators: Vec<&Ident> = schema.allocator_params_();
    let provider_generic_idents: Vec<Ident> = schema.decode_provider_args_();
    let provider_field_idents: Vec<Ident> = (0usize..provider_allocators.len())
        .map(schema_::provider_field_ident_)
        .collect();
    let provider_param_idents: Vec<Ident> = (0usize..provider_allocators.len())
        .map(schema_::provider_param_ident_)
        .collect();
    let variant_name_fn_ident = format_ident!("__denco_decode_match_variant_{}", ident);
    let variants = &enum_schema.variants;
    let children = enum_children_decode_(enum_schema, crate::wire_::GEN_FLAGS.enum_payload_)?;
    // batch 7：`enum_payload_` 打开时 payload 容器全部由容器子机接管，旧的
    // payload 序列 / map 专用状态机不再收集（保留在关闭分支，可整批回退）。
    let (vec_children, map_children) = if crate::wire_::GEN_FLAGS.enum_payload_ {
        (Vec::new(), Vec::new())
    } else {
        (
            enum_payload_vec_children_decode_(enum_schema),
            enum_payload_map_children_decode_(enum_schema),
        )
    };
    let payload_machines = if crate::wire_::GEN_FLAGS.enum_payload_ {
        enum_payload_machines_decode_(enum_schema, &children, &alloc_ctx, schema)?
    } else {
        Vec::new()
    };
    // payload 子机的槽 / 泛型 / 工厂 / 定义，以及事件转发 / null / 收尾 arm。
    let payload_machine_definitions: Vec<TokenStream2> = payload_machines
        .iter()
        .flat_map(|machine| machine.definitions_.iter().cloned())
        .collect();
    let payload_machine_slot_decls: Vec<TokenStream2> = payload_machines
        .iter()
        .map(|machine| {
            let slot = &machine.machine_slot_;
            let ty = &machine.machine_ty_;
            quote! { #slot: ::core::option::Option<#ty>, }
        })
        .collect();
    let payload_machine_slot_inits: Vec<TokenStream2> = payload_machines
        .iter()
        .map(|machine| {
            let slot = &machine.machine_slot_;
            quote! { #slot: ::core::option::Option::None, }
        })
        .collect();
    let payload_machine_generic_params: Vec<TokenStream2> = payload_machines
        .iter()
        .flat_map(|machine| machine.generics_.iter().cloned())
        .collect();
    let payload_machine_generic_idents: Vec<Ident> = payload_machines
        .iter()
        .flat_map(|machine| machine.generic_idents_.iter().cloned())
        .collect();
    let payload_machine_factory_decls: Vec<TokenStream2> = payload_machines
        .iter()
        .filter_map(|machine| {
            let slot = machine.factory_slot_.as_ref()?;
            let generic = machine.factory_generic_.as_ref()?;
            Some(quote! { #slot: #generic, })
        })
        .collect();
    let payload_machine_factory_params: Vec<TokenStream2> = payload_machines
        .iter()
        .filter_map(|machine| {
            let slot = machine.factory_slot_.as_ref()?;
            let generic = machine.factory_generic_.as_ref()?;
            Some(quote! { #slot: #generic })
        })
        .collect();
    let payload_machine_factory_inits: Vec<TokenStream2> = payload_machines
        .iter()
        .filter_map(|machine| {
            let slot = machine.factory_slot_.as_ref()?;
            Some(quote! { #slot, })
        })
        .collect();
    let payload_machine_factory_ctor_args: Vec<TokenStream2> = payload_machines
        .iter()
        .filter_map(|machine| machine.new_param_arg_.clone())
        .collect();
    let mut payload_machine_forward_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_machine_null_arms: Vec<TokenStream2> = Vec::new();

    let generic_params: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let generic = &child.generic_ident;
            let user_ty = &child.user_ty;
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #user_ty>
            }
        })
        .collect();
    let generic_idents: Vec<&Ident> = children.iter().map(|child| &child.generic_ident).collect();
    let child_params: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            let generic = &child.generic_ident;
            quote! { #slot: #generic }
        })
        .collect();
    let child_decls: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            let generic = &child.generic_ident;
            quote! { #slot: ::core::option::Option<#generic>, }
        })
        .collect();
    let child_inits: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            quote! { #slot: ::core::option::Option::Some(#slot), }
        })
        .collect();
    let child_ctor_args: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let user_ty = &child.user_ty;
            child_ctor_expr_(user_ty, &alloc_ctx)
        })
        .collect();
    let child_slot_for = |context: EnumChildContext| -> Ident {
        children
            .iter()
            .find(|child| child.context == context)
            .map(|child| child.slot_ident.clone())
            .expect("嵌套子槽必须存在")
    };

    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    // enum payload 容器：序列容器（leaf/用户类型元素）与自由 map。
    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    let vec_user_generic_params: Vec<TokenStream2> = vec_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let generic = &user.generic_ident;
            let user_ty = &user.user_ty;
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #user_ty>
            }
        })
        .collect();
    let vec_user_factory_generic_params: Vec<TokenStream2> = vec_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            child_factory_generic_param_(
                &user.factory_generic_ident,
                &user.generic_ident,
                &user.user_ty,
                &alloc_ctx,
            )
        })
        .collect();
    let vec_user_child_decls: Vec<TokenStream2> = vec_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.child_slot;
            let generic = &user.generic_ident;
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
            }
        })
        .collect();
    let vec_user_child_params: Vec<TokenStream2> = vec_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let vec_user_child_inits: Vec<TokenStream2> = vec_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.child_slot;
            let factory_slot = &user.factory_slot;
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
            }
        })
        .collect();
    let vec_user_ctor_args: Vec<TokenStream2> = vec_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let user_ty = &user.user_ty;
            child_factory_expr_(user_ty, &alloc_ctx)
        })
        .collect();
    let map_user_generic_params: Vec<TokenStream2> = map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let generic = &user.generic_ident;
            let user_ty = &user.user_ty;
            quote! {
                #generic: ::abs_denco::message::TrMessageDecoder<Output = #user_ty>
            }
        })
        .collect();
    let map_user_factory_generic_params: Vec<TokenStream2> = map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            child_factory_generic_param_(
                &user.factory_generic_ident,
                &user.generic_ident,
                &user.user_ty,
                &alloc_ctx,
            )
        })
        .collect();
    let map_user_child_decls: Vec<TokenStream2> = map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.child_slot;
            let generic = &user.generic_ident;
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
            }
        })
        .collect();
    let map_user_child_params: Vec<TokenStream2> = map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let map_user_child_inits: Vec<TokenStream2> = map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.child_slot;
            let factory_slot = &user.factory_slot;
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
            }
        })
        .collect();
    let map_user_ctor_args: Vec<TokenStream2> = map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let user_ty = &user.user_ty;
            child_factory_expr_(user_ty, &alloc_ctx)
        })
        .collect();
    // map 的 key 槽：payload 位置 map 容器在解析 entry 前先落 key。
    let map_key_decls: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            let slot = &child.key_slot;
            let key_ty = &child.key_ty;
            quote! { #slot: ::core::option::Option<#key_ty>, }
        })
        .collect();
    let map_key_inits: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            let slot = &child.key_slot;
            quote! { #slot: ::core::option::Option::None, }
        })
        .collect();
    let all_generic_params: Vec<TokenStream2> = generic_params
        .iter()
        .cloned()
        .chain(vec_user_generic_params.iter().cloned())
        .chain(vec_user_factory_generic_params.iter().cloned())
        .chain(map_user_generic_params.iter().cloned())
        .chain(map_user_factory_generic_params.iter().cloned())
        .chain(payload_machine_generic_params.iter().cloned())
        .collect();
    // 泛型实参顺序必须与 `all_generic_params` 完全一致：先是各自全部子机泛型，
    // 再是全部工厂泛型（交错会导致 impl 泛型实参错位）。
    let mut all_generic_idents: Vec<Ident> = generic_idents
        .iter()
        .map(|ident| (*ident).clone())
        .collect();
    all_generic_idents.extend(
        vec_children
            .iter()
            .filter_map(|child| child.user.as_ref())
            .map(|user| user.generic_ident.clone()),
    );
    all_generic_idents.extend(
        vec_children
            .iter()
            .filter_map(|child| child.user.as_ref())
            .map(|user| user.factory_generic_ident.clone()),
    );
    all_generic_idents.extend(
        map_children
            .iter()
            .filter_map(|child| child.user.as_ref())
            .map(|user| user.generic_ident.clone()),
    );
    all_generic_idents.extend(
        map_children
            .iter()
            .filter_map(|child| child.user.as_ref())
            .map(|user| user.factory_generic_ident.clone()),
    );
    all_generic_idents.extend(payload_machine_generic_idents.iter().cloned());
    let all_child_params: Vec<TokenStream2> = child_params
        .iter()
        .cloned()
        .chain(vec_user_child_params.iter().cloned())
        .chain(map_user_child_params.iter().cloned())
        .chain(payload_machine_factory_params.iter().cloned())
        .collect();
    let all_child_decls: Vec<TokenStream2> = child_decls
        .iter()
        .cloned()
        .chain(vec_user_child_decls.iter().cloned())
        .chain(map_user_child_decls.iter().cloned())
        .chain(map_key_decls.iter().cloned())
        .chain(payload_machine_slot_decls.iter().cloned())
        .chain(payload_machine_factory_decls.iter().cloned())
        .collect();
    let all_child_inits: Vec<TokenStream2> = child_inits
        .iter()
        .cloned()
        .chain(vec_user_child_inits.iter().cloned())
        .chain(map_user_child_inits.iter().cloned())
        .chain(map_key_inits.iter().cloned())
        .chain(payload_machine_slot_inits.iter().cloned())
        .chain(payload_machine_factory_inits.iter().cloned())
        .collect();
    let mut all_child_ctor_args: Vec<TokenStream2> = child_ctor_args.clone();
    all_child_ctor_args.extend(vec_user_ctor_args.iter().cloned());
    all_child_ctor_args.extend(map_user_ctor_args.iter().cloned());
    all_child_ctor_args.extend(payload_machine_factory_ctor_args.iter().cloned());
    // payload 容器结束后的收尾代码（按扁平序号索引），在 variant 循环内填充。
    let mut vec_finish_code: Vec<Option<TokenStream2>> = vec![None; vec_children.len()];
    let mut map_finish_code: Vec<Option<TokenStream2>> = vec![None; map_children.len()];

    let mut slot_decls: Vec<TokenStream2> = Vec::new();
    let mut slot_inits: Vec<TokenStream2> = Vec::new();
    let mut variant_name_checks: Vec<TokenStream2> = Vec::new();
    let mut variant_tag_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_value_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_seq_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_seq_value_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_seq_end_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_array_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_array_value_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_array_end_arms: Vec<TokenStream2> = Vec::new();
    let mut tuple_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut tuple_value_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_field_fns: Vec<TokenStream2> = Vec::new();
    let mut struct_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_field_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_value_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_seq_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_seq_null_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_seq_value_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_seq_end_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_end_arms: Vec<TokenStream2> = Vec::new();
    // P3-5c/c2：enum payload / struct variant 字段的借用切片累积缓冲槽
    // （`Vec<T, A>`，SeqEnd 后 leak 成 `&'a [T]` / `&'a mut [T]`）。
    let mut borrowed_seq_accum_decls: Vec<TokenStream2> = Vec::new();
    let mut borrowed_seq_accum_inits: Vec<TokenStream2> = Vec::new();
    // P3-5c/c2b：tuple 元素借用切片（`&'a [T]`）的累积缓冲槽。
    for child in &vec_children {
        let Some(borrowed) = &child.borrowed else {
            continue;
        };
        let alloc_kind = alloc_ctx
            .borrowed_allocator_kind_()
            .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
        let alloc_ty = alloc_kind.type_tokens_();
        let alloc_expr_new = alloc_kind.alloc_value_new_();
        let accum = &borrowed.accum;
        let elem_ty = &child.elem_ty;
        borrowed_seq_accum_decls.push(quote! {
            #accum: ::abs_denco::allocator::Vec<#elem_ty, #alloc_ty>,
        });
        borrowed_seq_accum_inits.push(quote! {
            #accum: ::abs_denco::allocator::Vec::new_in(#alloc_expr_new),
        });
    }
    let mut child_newtype_arms: Vec<TokenStream2> = Vec::new();
    let mut child_tuple_arms: Vec<TokenStream2> = Vec::new();
    let mut child_struct_arms: Vec<TokenStream2> = Vec::new();
    let mut child_struct_opt_arms: Vec<TokenStream2> = Vec::new();

    for (variant_index, variant) in variants.iter().enumerate() {
        let variant_ident = &variant.ident;
        let mut names = vec![variant.name.clone()];
        names.extend(variant.aliases.iter().cloned());
        for alias in names {
            variant_name_checks.push(quote! {
                if __name == #alias {
                    return ::core::option::Option::Some(#variant_index);
                }
            });
        }
        let variant_tag = variant.tag;
        variant_tag_arms.push(quote! {
            else if __tag == #variant_tag {
                #variant_index
            }
        });
        match &variant.shape {
            VariantShape::Unit => {
                payload_begin_arms.push(quote! {
                    #variant_index => {
                        self.state_ = #state_ident::PayloadValue(#variant_index);
                        ::core::result::Result::Ok(DecodeAction::NeedValue {
                            kind: ::abs_denco::message::TokenKind::Unit,
                        })
                    }
                });
                payload_value_arms.push(quote! {
                    #variant_index => {
                        if kind != ::abs_denco::message::TokenKind::Unit
                            || !matches!(value, ::abs_denco::message::ValueRef::Null)
                        {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                        self.output_ = ::core::option::Option::Some(#ident::#variant_ident);
                        self.state_ = #state_ident::UnionEnd;
                        ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                    }
                });
            }
            VariantShape::Newtype(element) => {
                let slot = format_ident!("__slot_newtype_{}_", variant_index);
                let element_ty = &element.ty;
                slot_decls.push(quote! {
                    #slot: ::core::option::Option<#element_ty>,
                });
                slot_inits.push(quote! {
                    #slot: ::core::option::Option::None,
                });
                if let Some(machine) = enum_payload_machine_for_(
                    &payload_machines,
                    EnumChildContext::Newtype(variant_index),
                ) {
                    let start_block =
                        build_enum_payload_machine_start_block_(machine, &state_ident);
                    payload_begin_arms.push(quote! {
                        #variant_index => {
                            #start_block
                        }
                    });
                    let fill = quote! {
                        self.output_ = ::core::option::Option::Some(
                            #ident::#variant_ident(__output),
                        );
                        self.state_ = #state_ident::UnionEnd;
                        return ::core::result::Result::Ok(DecodeAction::NeedEnumEnd);
                    };
                    payload_machine_forward_arms.push(build_enum_payload_machine_forward_arm_(
                        machine,
                        &state_ident,
                        fill,
                    ));
                    continue;
                }
                match element.wire {
                    // P3-5c/c2a：newtype payload 是借用切片（leaf 元素）——
                    // 累积 `Vec<T, A>`，SeqEnd 后 `into_boxed_slice → Box::leak`
                    // 得到 `&'a [T]` / `&'a mut [T]`。
                    WireShape::BorrowedSliceLeaf { kind, mutable } => {
                        let kind_tokens = kind.token_kind();
                        let accum = format_ident!("__borrowed_payload_{}_", variant_index);
                        let alloc_kind = alloc_ctx
                            .borrowed_allocator_kind_()
                            .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
                        let alloc_ty = alloc_kind.type_tokens_();
                        let alloc_expr_new = alloc_kind.alloc_value_new_();
                        let alloc_expr_self = alloc_kind.alloc_value_self_();
                        let elem_ty = crate::schema_::borrowed_slice_elem_ty_(&element.ty);
                        borrowed_seq_accum_decls.push(quote! {
                            #accum: ::abs_denco::allocator::Vec<#elem_ty, #alloc_ty>,
                        });
                        borrowed_seq_accum_inits.push(quote! {
                            #accum: ::abs_denco::allocator::Vec::new_in(#alloc_expr_new),
                        });
                        payload_begin_arms.push(quote! {
                            #variant_index => {
                                self.state_ = #state_ident::PayloadSeqBegin(#variant_index);
                                ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                            }
                        });
                        payload_seq_begin_arms.push(quote! {
                            #variant_index => {
                                self.#accum = ::abs_denco::allocator::Vec::new_in(
                                    #alloc_expr_self,
                                );
                                self.state_ = #state_ident::PayloadSeqElem(#variant_index);
                                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                    elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                    allow_null: false,
                                })
                            }
                        });
                        let element_expr = build_element_expr_(kind, false, &elem_ty, &alloc_ctx);
                        payload_seq_value_arms.push(quote! {
                            #variant_index => {
                                if kind != #kind_tokens {
                                    return ::core::result::Result::Err(
                                        TrMessageError::WrongType,
                                    );
                                }
                                #element_expr
                                self.#accum.push(__element);
                                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                    elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                    allow_null: false,
                                })
                            }
                        });
                        let leaked_expr = if mutable {
                            quote! { __leaked }
                        } else {
                            quote! { &*__leaked }
                        };
                        payload_seq_end_arms.push(quote! {
                            #variant_index => {
                                let __vec = ::core::mem::replace(
                                    &mut self.#accum,
                                    ::abs_denco::allocator::Vec::new_in(#alloc_expr_self),
                                );
                                let __boxed: ::abs_denco::allocator::Box<[#elem_ty], #alloc_ty> =
                                    __vec.into_boxed_slice();
                                let __leaked = ::abs_denco::allocator::Box::leak(__boxed);
                                self.#slot = ::core::option::Option::Some(#leaked_expr);
                                self.output_ = ::core::option::Option::Some(
                                    #ident::#variant_ident(
                                        match self.#slot.take() {
                                            ::core::option::Option::Some(__value) => __value,
                                            ::core::option::Option::None => {
                                                return ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                );
                                            }
                                        },
                                    ),
                                );
                                self.state_ = #state_ident::UnionEnd;
                                ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                            }
                        });
                    }
                    // P3-5c：newtype payload 是可即时拷贝的借用 leaf（`V(&'a str)` /
                    // `V(&'a [u8])`），payload 槽是 enum parser 的槽。
                    WireShape::BorrowedStr | WireShape::BorrowedBytes { .. } => {
                        let elem = borrowed_leaf_from_wire_(element.wire)
                            .expect("借用 leaf 形态必须可识别");
                        let kind_tokens = elem.leaf_kind_().token_kind();
                        payload_begin_arms.push(quote! {
                            #variant_index => {
                                self.state_ = #state_ident::PayloadValue(#variant_index);
                                ::core::result::Result::Ok(DecodeAction::NeedValue {
                                    kind: #kind_tokens,
                                })
                            }
                        });
                        let store = borrowed_leaf_payload_store_expr_(elem, &slot, &alloc_ctx);
                        payload_value_arms.push(quote! {
                            #variant_index => {
                                if kind != #kind_tokens {
                                    return ::core::result::Result::Err(
                                        TrMessageError::WrongType,
                                    );
                                }
                                #store
                                self.output_ = ::core::option::Option::Some(
                                    #ident::#variant_ident(
                                        match self.#slot.take() {
                                            ::core::option::Option::Some(__value) => __value,
                                            ::core::option::Option::None => {
                                                return ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                );
                                            }
                                        },
                                    ),
                                );
                                self.state_ = #state_ident::UnionEnd;
                                ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                            }
                        });
                    }
                    WireShape::VecBorrowedLeaf { .. }
                    | WireShape::ArrayBorrowedLeaf { .. }
                    | WireShape::WrappedBorrowedLeaf { .. } => {
                        return Err(Error::new_spanned(
                            element_ty,
                            "denco derive 暂不支持 enum payload 的借用容器（`Vec<&'a str>` 等 payload 留后续阶段；`&'a str` / `&'a [u8]` payload 已支持）",
                        ));
                    }
                    WireShape::Leaf(kind) => {
                        let kind_tokens = kind.token_kind();
                        payload_begin_arms.push(quote! {
                            #variant_index => {
                                self.state_ = #state_ident::PayloadValue(#variant_index);
                                ::core::result::Result::Ok(DecodeAction::NeedValue {
                                    kind: #kind_tokens,
                                })
                            }
                        });
                        let store = build_leaf_store_(
                            kind,
                            &slot,
                            false,
                            &element.allocator,
                            &element.ty,
                            &alloc_ctx,
                        );
                        payload_value_arms.push(quote! {
                            #variant_index => {
                                if kind != #kind_tokens {
                                    return ::core::result::Result::Err(TrMessageError::WrongType);
                                }
                                #store
                                self.output_ = ::core::option::Option::Some(
                                    #ident::#variant_ident(
                                        match self.#slot.take() {
                                            ::core::option::Option::Some(__value) => __value,
                                            ::core::option::Option::None => {
                                                return ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                );
                                            }
                                        },
                                    ),
                                );
                                self.state_ = #state_ident::UnionEnd;
                                ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                            }
                        });
                    }
                    WireShape::VecLeaf {
                        container,
                        kind,
                        elem_optional,
                    } => {
                        let kind_tokens = kind.token_kind();
                        payload_begin_arms.push(quote! {
                            #variant_index => {
                                self.state_ = #state_ident::PayloadSeqBegin(#variant_index);
                                ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                            }
                        });
                        let new_expr = container.new_expr_(&element.allocator);
                        payload_seq_begin_arms.push(quote! {
                            #variant_index => {
                                self.#slot = ::core::option::Option::Some(#new_expr);
                                self.state_ = #state_ident::PayloadSeqElem(#variant_index);
                                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                    elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                    allow_null: #elem_optional,
                                })
                            }
                        });
                        let element_expr = build_element_expr_(
                            kind,
                            elem_optional,
                            &crate::schema_::sequence_elem_decl_ty_(&element.ty),
                            &alloc_ctx,
                        );
                        let push_stmt =
                            container.push_stmt_(quote! { __vec }, quote! { __element });
                        payload_seq_value_arms.push(quote! {
                            #variant_index => {
                                if kind != #kind_tokens {
                                    return ::core::result::Result::Err(TrMessageError::WrongType);
                                }
                                #element_expr
                                match self.#slot.as_mut() {
                                    ::core::option::Option::Some(__vec) => {
                                        #push_stmt
                                    }
                                    ::core::option::Option::None => {
                                        return ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        );
                                    }
                                }
                                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                    elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                    allow_null: #elem_optional,
                                })
                            }
                        });
                        payload_seq_end_arms.push(quote! {
                            #variant_index => {
                                self.output_ = ::core::option::Option::Some(
                                    #ident::#variant_ident(
                                        match self.#slot.take() {
                                            ::core::option::Option::Some(__value) => __value,
                                            ::core::option::Option::None => {
                                                return ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                );
                                            }
                                        },
                                    ),
                                );
                                self.state_ = #state_ident::UnionEnd;
                                ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                            }
                        });
                    }
                    // P3-5c/c2c：借用切片（用户类型元素 `&'a [Inner]`）复用
                    // 统一序列状态机（每元素子机 + 借用累积 + leak）。
                    WireShape::VecUser { .. } | WireShape::SliceUser { .. } => {
                        let context = EnumChildContext::Newtype(variant_index);
                        let ordinal = enum_payload_vec_ordinal_(&vec_children, context)
                            .expect("序列容器子机必须存在");
                        payload_begin_arms.push(quote! {
                            #variant_index => {
                                self.state_ = #state_ident::PayloadSeqStart(#ordinal);
                                ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                            }
                        });
                        vec_finish_code[ordinal] = Some(quote! {
                            let __value = match self.#slot.take() {
                                ::core::option::Option::Some(__value) => __value,
                                ::core::option::Option::None => {
                                    return ::core::result::Result::Err(
                                        TrMessageError::UnexpectedToken,
                                    );
                                }
                            };
                            self.output_ = ::core::option::Option::Some(
                                #ident::#variant_ident(__value),
                            );
                            self.state_ = #state_ident::UnionEnd;
                            return ::core::result::Result::Ok(DecodeAction::NeedEnumEnd);
                        });
                    }
                    WireShape::MapLeaf { .. } | WireShape::MapUser { .. } => {
                        let context = EnumChildContext::Newtype(variant_index);
                        let ordinal = enum_payload_map_ordinal_(&map_children, context)
                            .expect("map 子机必须存在");
                        payload_begin_arms.push(quote! {
                            #variant_index => {
                                self.state_ = #state_ident::PayloadMapStart(#ordinal);
                                ::core::result::Result::Ok(DecodeAction::NeedMapBegin)
                            }
                        });
                        map_finish_code[ordinal] = Some(quote! {
                            let __value = match self.#slot.take() {
                                ::core::option::Option::Some(__value) => __value,
                                ::core::option::Option::None => {
                                    return ::core::result::Result::Err(
                                        TrMessageError::UnexpectedToken,
                                    );
                                }
                            };
                            self.output_ = ::core::option::Option::Some(
                                #ident::#variant_ident(__value),
                            );
                            self.state_ = #state_ident::UnionEnd;
                            return ::core::result::Result::Ok(DecodeAction::NeedEnumEnd);
                        });
                    }
                    WireShape::WrappedLeaf { container, kind } => {
                        let kind_tokens = kind.token_kind();
                        payload_begin_arms.push(quote! {
                            #variant_index => {
                                self.state_ = #state_ident::PayloadValue(#variant_index);
                                ::core::result::Result::Ok(DecodeAction::NeedValue {
                                    kind: #kind_tokens,
                                })
                            }
                        });
                        let store = build_wrapped_leaf_store_(
                            kind,
                            &slot,
                            false,
                            container,
                            &element.allocator,
                            &crate::schema_::wrapper_inner_ty_(&element.ty),
                            &alloc_ctx,
                        );
                        payload_value_arms.push(quote! {
                            #variant_index => {
                                if kind != #kind_tokens {
                                    return ::core::result::Result::Err(TrMessageError::WrongType);
                                }
                                #store
                                let __value = match self.#slot.take() {
                                    ::core::option::Option::Some(__value) => __value,
                                    ::core::option::Option::None => {
                                        return ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        );
                                    }
                                };
                                self.output_ = ::core::option::Option::Some(
                                    #ident::#variant_ident(__value),
                                );
                                self.state_ = #state_ident::UnionEnd;
                                ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                            }
                        });
                    }
                    // P3-5c/C3(c-1)：newtype payload 是定长数组（leaf 元素）——
                    // 复用 struct 字段的「定长槽 + ArrayBegin/Value/End」流程。
                    WireShape::ArrayLeaf { kind, len } => {
                        let kind_tokens = kind.token_kind();
                        let aux = format_ident!("__array_payload_{}_", variant_index);
                        let elem_ty = crate::schema_::seq_user_elem_ty_(&element.ty);
                        slot_decls.push(quote! {
                            #aux: [::core::option::Option<#elem_ty>; #len],
                        });
                        slot_inits.push(quote! {
                            #aux: ::core::array::from_fn(|_| ::core::option::Option::None),
                        });
                        payload_begin_arms.push(quote! {
                            #variant_index => {
                                self.state_ = #state_ident::PayloadArrayBegin(#variant_index);
                                ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                            }
                        });
                        payload_array_begin_arms.push(quote! {
                            #variant_index => {
                                if let ::core::option::Option::Some(__count) = count
                                    && __count != #len
                                {
                                    return ::core::result::Result::Err(
                                        TrMessageError::CountMismatch,
                                    );
                                }
                                self.#aux =
                                    ::core::array::from_fn(|_| ::core::option::Option::None);
                                if #len == 0usize {
                                    self.state_ =
                                        #state_ident::PayloadArrayEnd(#variant_index);
                                    return ::core::result::Result::Ok(
                                        DecodeAction::NeedSeqEnd,
                                    );
                                }
                                self.state_ = #state_ident::PayloadArrayValue(
                                    #variant_index,
                                    0usize,
                                );
                                ::core::result::Result::Ok(DecodeAction::NeedValue {
                                    kind: #kind_tokens,
                                })
                            }
                        });
                        let value_expr = leaf_value_expr_(
                            kind,
                            &crate::schema_::seq_user_elem_ty_(&element.ty),
                            quote! { __payload },
                            &alloc_ctx,
                        );
                        let variant = kind.value_variant();
                        for offset in 0usize..len {
                            let advance = if offset + 1usize < len {
                                quote! {
                                    self.state_ = #state_ident::PayloadArrayValue(
                                        #variant_index,
                                        #offset + 1usize,
                                    );
                                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                                        kind: #kind_tokens,
                                    })
                                }
                            } else {
                                quote! {
                                    self.state_ =
                                        #state_ident::PayloadArrayEnd(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedSeqEnd)
                                }
                            };
                            payload_array_value_arms.push(quote! {
                                (#variant_index, #offset) => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    let __value = match value {
                                        #variant(__payload) => #value_expr,
                                        _ => {
                                            return ::core::result::Result::Err(
                                                TrMessageError::WrongType,
                                            );
                                        }
                                    };
                                    match self.#aux.get_mut(#offset) {
                                        ::core::option::Option::Some(__slot) => {
                                            *__slot = ::core::option::Option::Some(__value);
                                        }
                                        ::core::option::Option::None => {
                                            return ::core::result::Result::Err(
                                                TrMessageError::UnexpectedToken,
                                            );
                                        }
                                    }
                                    #advance
                                }
                            });
                        }
                        payload_array_end_arms.push(quote! {
                            #variant_index => {
                                let mut __slots = ::core::mem::replace(
                                    &mut self.#aux,
                                    ::core::array::from_fn(|_| {
                                        ::core::option::Option::None
                                    }),
                                );
                                let __array = ::core::array::from_fn(|__i| {
                                    match __slots[__i].take() {
                                        ::core::option::Option::Some(__value) => __value,
                                        ::core::option::Option::None => {
                                            ::core::default::Default::default()
                                        }
                                    }
                                });
                                self.#slot = ::core::option::Option::Some(__array);
                                self.output_ = ::core::option::Option::Some(
                                    #ident::#variant_ident(
                                        match self.#slot.take() {
                                            ::core::option::Option::Some(__value) => __value,
                                            ::core::option::Option::None => {
                                                return ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                );
                                            }
                                        },
                                    ),
                                );
                                self.state_ = #state_ident::UnionEnd;
                                ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                            }
                        });
                    }
                    // P3-5c/C3(c-1)：newtype payload 是 owned 切片
                    // （`Box<[T],A>` / `Rc<[T],A>` / `Arc<[T],A>`，leaf 元素）。
                    WireShape::OwnedSlice { container: _, kind } => {
                        let alloc_ty = element.allocator.type_tokens_();
                        let alloc_expr_new = element.allocator.alloc_value_new_();
                        let alloc_expr_self = element.allocator.alloc_value_self_();
                        if kind == LeafKind::Bytes {
                            // `Box<[u8]>` 等映射 Bytes 单值。
                            payload_begin_arms.push(quote! {
                                #variant_index => {
                                    self.state_ =
                                        #state_ident::PayloadValue(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                                        kind: ::abs_denco::message::TokenKind::Bytes,
                                    })
                                }
                            });
                            payload_value_arms.push(quote! {
                                #variant_index => {
                                    if kind != ::abs_denco::message::TokenKind::Bytes {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    let __payload = match value {
                                        ::abs_denco::message::ValueRef::Bytes(__payload) => {
                                            __payload
                                        }
                                        _ => {
                                            return ::core::result::Result::Err(
                                                TrMessageError::WrongType,
                                            );
                                        }
                                    };
                                    let mut __vec: ::abs_denco::allocator::Vec<
                                        u8,
                                        #alloc_ty,
                                    > = ::abs_denco::allocator::Vec::new_in(#alloc_expr_self);
                                    __vec.extend_from_slice(__payload);
                                    let __out: #element_ty = __vec.into();
                                    self.#slot = ::core::option::Option::Some(__out);
                                    self.output_ = ::core::option::Option::Some(
                                        #ident::#variant_ident(
                                            match self.#slot.take() {
                                                ::core::option::Option::Some(__value) => {
                                                    __value
                                                }
                                                ::core::option::Option::None => {
                                                    return ::core::result::Result::Err(
                                                        TrMessageError::UnexpectedToken,
                                                    );
                                                }
                                            },
                                        ),
                                    );
                                    self.state_ = #state_ident::UnionEnd;
                                    ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                                }
                            });
                        } else {
                            let kind_tokens = kind.token_kind();
                            let accum = format_ident!("__owned_payload_{}_", variant_index);
                            let elem_ty = crate::schema_::seq_user_elem_ty_(&element.ty);
                            slot_decls.push(quote! {
                                #accum: ::abs_denco::allocator::Vec<#elem_ty, #alloc_ty>,
                            });
                            slot_inits.push(quote! {
                                #accum: ::abs_denco::allocator::Vec::new_in(
                                    #alloc_expr_new,
                                ),
                            });
                            payload_begin_arms.push(quote! {
                                #variant_index => {
                                    self.state_ =
                                        #state_ident::PayloadSeqBegin(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                                }
                            });
                            payload_seq_begin_arms.push(quote! {
                                #variant_index => {
                                    self.#accum = ::abs_denco::allocator::Vec::new_in(
                                        #alloc_expr_self,
                                    );
                                    self.state_ =
                                        #state_ident::PayloadSeqElem(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                        elem: ::abs_denco::message::ElemKind::Value(
                                            #kind_tokens,
                                        ),
                                        allow_null: false,
                                    })
                                }
                            });
                            let value_expr = leaf_value_expr_(
                                kind,
                                &crate::schema_::seq_user_elem_ty_(&element.ty),
                                quote! { __payload },
                                &alloc_ctx,
                            );
                            let variant = kind.value_variant();
                            payload_seq_value_arms.push(quote! {
                                #variant_index => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    let __element = match value {
                                        #variant(__payload) => #value_expr,
                                        _ => {
                                            return ::core::result::Result::Err(
                                                TrMessageError::WrongType,
                                            );
                                        }
                                    };
                                    self.#accum.push(__element);
                                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                        elem: ::abs_denco::message::ElemKind::Value(
                                            #kind_tokens,
                                        ),
                                        allow_null: false,
                                    })
                                }
                            });
                            payload_seq_end_arms.push(quote! {
                                #variant_index => {
                                    let __vec = ::core::mem::replace(
                                        &mut self.#accum,
                                        ::abs_denco::allocator::Vec::new_in(
                                            #alloc_expr_self,
                                        ),
                                    );
                                    let __out: #element_ty = __vec.into();
                                    self.#slot = ::core::option::Option::Some(__out);
                                    self.output_ = ::core::option::Option::Some(
                                        #ident::#variant_ident(
                                            match self.#slot.take() {
                                                ::core::option::Option::Some(__value) => {
                                                    __value
                                                }
                                                ::core::option::Option::None => {
                                                    return ::core::result::Result::Err(
                                                        TrMessageError::UnexpectedToken,
                                                    );
                                                }
                                            },
                                        ),
                                    );
                                    self.state_ = #state_ident::UnionEnd;
                                    ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                                }
                            });
                        }
                    }
                    WireShape::ArrayUser { .. }
                    | WireShape::OwnedSliceUser { .. }
                    | WireShape::NestedSeq { .. }
                    | WireShape::VecMap { .. }
                    | WireShape::MapNestedSeq { .. } => {
                        return Err(Error::new_spanned(
                            element_ty,
                            "denco derive 暂不支持 enum payload 为固定数组（用户类型元素）/owned 切片（用户类型元素）/借用容器/嵌套序列/map 序列（当前 payload 支持 Vec/序列容器、自由 map、Box/Rc/Arc 包装、借用 leaf/借用切片与 leaf 元素数组/owned 切片）",
                        ));
                    }
                    WireShape::UserType | WireShape::WrappedUser { .. } => {
                        let context = EnumChildContext::Newtype(variant_index);
                        let child_slot = child_slot_for(context);
                        let wrap_output = match element.wire {
                            WireShape::WrappedUser { container } => {
                                container.wrap_expr_(quote! { __output }, &element.allocator)
                            }
                            _ => quote! { __output },
                        };
                        payload_begin_arms.push(quote! {
                            #variant_index => {
                                self.state_ = #state_ident::ChildNewtype(#variant_index);
                                match self.#child_slot.as_ref() {
                                    ::core::option::Option::Some(__child) => {
                                        ::core::result::Result::Ok(__child.start())
                                    }
                                    ::core::option::Option::None => {
                                        ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        )
                                    }
                                }
                            }
                        });
                        child_newtype_arms.push(quote! {
                            #variant_index => {
                                let __action = match self.#child_slot.as_mut() {
                                    ::core::option::Option::Some(__child) => {
                                        __child.on_event(__event)?
                                    }
                                    ::core::option::Option::None => {
                                        return ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        );
                                    }
                                };
                                if matches!(__action, DecodeAction::Done) {
                                    let Some(__child) = self.#child_slot.take() else {
                                        return ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        );
                                    };
                                    let __output = match __child.finish() {
                                        ::core::result::Result::Ok(__output) => __output,
                                        ::core::result::Result::Err(_) => {
                                            return ::core::result::Result::Err(
                                                TrMessageError::UnexpectedToken,
                                            );
                                        }
                                    };
                                    self.output_ = ::core::option::Option::Some(
                                        #ident::#variant_ident(#wrap_output),
                                    );
                                    self.state_ = #state_ident::UnionEnd;
                                    ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                                } else {
                                    ::core::result::Result::Ok(__action)
                                }
                            }
                        });
                    }
                }
            }
            VariantShape::Tuple(elements) => {
                let arity = elements.len();
                for (element_index, element) in elements.iter().enumerate() {
                    let slot = format_ident!("__slot_tuple_{}_{}_", variant_index, element_index);
                    let element_ty = &element.ty;
                    slot_decls.push(quote! {
                        #slot: ::core::option::Option<#element_ty>,
                    });
                    slot_inits.push(quote! {
                        #slot: ::core::option::Option::None,
                    });
                }
                // 生成「请求第 k 个元素」的代码。
                let request_code = |element_index: usize| -> TokenStream2 {
                    let element = &elements[element_index];
                    let context = EnumChildContext::Tuple(variant_index, element_index);
                    if let Some(machine) = enum_payload_machine_for_(&payload_machines, context) {
                        return build_enum_payload_machine_start_block_(machine, &state_ident);
                    }
                    match element.wire {
                        WireShape::Leaf(kind) | WireShape::WrappedLeaf { kind, .. } => {
                            let kind_tokens = kind.token_kind();
                            quote! {
                                self.state_ = #state_ident::TupleValue(#variant_index, #element_index);
                                return ::core::result::Result::Ok(DecodeAction::NeedValue {
                                    kind: #kind_tokens,
                                });
                            }
                        }
                        WireShape::UserType | WireShape::WrappedUser { .. } => {
                            let child_slot = child_slot_for(context);
                            quote! {
                                self.state_ = #state_ident::ChildTuple(#variant_index, #element_index);
                                return match self.#child_slot.as_ref() {
                                    ::core::option::Option::Some(__child) => {
                                        ::core::result::Result::Ok(__child.start())
                                    }
                                    ::core::option::Option::None => {
                                        ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        )
                                    }
                                };
                            }
                        }
                        WireShape::BorrowedStr | WireShape::BorrowedBytes { .. } => {
                            let elem = borrowed_leaf_from_wire_(element.wire)
                                .expect("借用 leaf 形态必须可识别");
                            let kind_tokens = elem.leaf_kind_().token_kind();
                            quote! {
                                self.state_ = #state_ident::TupleValue(
                                    #variant_index,
                                    #element_index,
                                );
                                return ::core::result::Result::Ok(DecodeAction::NeedValue {
                                    kind: #kind_tokens,
                                });
                            }
                        }
                        // P3-5c/c2b/c2c：tuple 元素是借用切片（leaf/用户类型元素）。
                        WireShape::BorrowedSliceLeaf { .. }
                        | WireShape::VecLeaf { .. }
                        | WireShape::VecUser { .. }
                        | WireShape::SliceUser { .. } => {
                            let ordinal = enum_payload_vec_ordinal_(&vec_children, context)
                                .expect("序列容器子机必须存在");
                            quote! {
                                self.state_ = #state_ident::PayloadSeqStart(#ordinal);
                                return ::core::result::Result::Ok(DecodeAction::NeedSeqBegin);
                            }
                        }
                        WireShape::MapLeaf { .. } | WireShape::MapUser { .. } => {
                            let ordinal = enum_payload_map_ordinal_(&map_children, context)
                                .expect("map 子机必须存在");
                            quote! {
                                self.state_ = #state_ident::PayloadMapStart(#ordinal);
                                return ::core::result::Result::Ok(DecodeAction::NeedMapBegin);
                            }
                        }
                        WireShape::ArrayLeaf { .. }
                        | WireShape::ArrayUser { .. }
                        | WireShape::OwnedSlice { .. }
                        | WireShape::VecBorrowedLeaf { .. }
                        | WireShape::ArrayBorrowedLeaf { .. }
                        | WireShape::WrappedBorrowedLeaf { .. }
                        | WireShape::OwnedSliceUser { .. }
                        | WireShape::NestedSeq { .. }
                        | WireShape::VecMap { .. }
                        | WireShape::MapNestedSeq { .. } => quote! {
                            ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                        },
                    }
                };
                // 生成「第 k 个元素完成后」的代码：请求下一个或构造输出。
                let advance_code = |element_index: usize| -> TokenStream2 {
                    if element_index + 1usize < arity {
                        return request_code(element_index + 1usize);
                    }
                    let mut takes: Vec<TokenStream2> = Vec::new();
                    for take_index in 0usize..arity {
                        let take_slot =
                            format_ident!("__slot_tuple_{}_{}_", variant_index, take_index);
                        takes.push(quote! {
                            match self.#take_slot.take() {
                                ::core::option::Option::Some(__value) => __value,
                                ::core::option::Option::None => {
                                    return ::core::result::Result::Err(
                                        TrMessageError::UnexpectedToken,
                                    );
                                }
                            },
                        });
                    }
                    quote! {
                        self.output_ = ::core::option::Option::Some(
                            #ident::#variant_ident(#(#takes)*),
                        );
                        // 先消费 payload tuple 自己的 `SeqEnd`（见 `TupleEnd`），
                        // 再由 `UnionEnd` 消费 union 的 `SeqEnd`。
                        self.state_ = #state_ident::TupleEnd(#variant_index);
                        return ::core::result::Result::Ok(DecodeAction::NeedSeqEnd);
                    }
                };
                payload_begin_arms.push(quote! {
                    #variant_index => {
                        self.state_ = #state_ident::TupleBegin(#variant_index);
                        ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                    }
                });
                let first_request = request_code(0usize);
                tuple_begin_arms.push(quote! {
                    #variant_index => {
                        if let ::core::option::Option::Some(__count) = count
                            && __count != #arity
                        {
                            return ::core::result::Result::Err(TrMessageError::CountMismatch);
                        }
                        #first_request
                    }
                });
                let mut value_element_arms: Vec<TokenStream2> = Vec::new();
                for (element_index, element) in elements.iter().enumerate() {
                    let advance = advance_code(element_index);
                    if let Some(machine) = enum_payload_machine_for_(
                        &payload_machines,
                        EnumChildContext::Tuple(variant_index, element_index),
                    ) {
                        let element_slot =
                            format_ident!("__slot_tuple_{}_{}_", variant_index, element_index);
                        let fill = quote! {
                            self.#element_slot = ::core::option::Option::Some(__output);
                            #advance
                        };
                        payload_machine_forward_arms.push(build_enum_payload_machine_forward_arm_(
                            machine,
                            &state_ident,
                            fill,
                        ));
                        continue;
                    }
                    match element.wire {
                        // P3-5c：tuple payload 元素是可即时拷贝的借用 leaf。
                        WireShape::BorrowedStr | WireShape::BorrowedBytes { .. } => {
                            let elem = borrowed_leaf_from_wire_(element.wire)
                                .expect("借用 leaf 形态必须可识别");
                            let kind_tokens = elem.leaf_kind_().token_kind();
                            let slot =
                                format_ident!("__slot_tuple_{}_{}_", variant_index, element_index);
                            let store = borrowed_leaf_payload_store_expr_(elem, &slot, &alloc_ctx);
                            value_element_arms.push(quote! {
                                #element_index => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    #store
                                    #advance
                                }
                            });
                        }
                        WireShape::VecBorrowedLeaf { .. }
                        | WireShape::ArrayBorrowedLeaf { .. }
                        | WireShape::WrappedBorrowedLeaf { .. } => {
                            return Err(Error::new_spanned(
                                &element.ty,
                                "denco derive 暂不支持 enum payload 的借用容器（`Vec<&'a str>` 等 payload 留后续阶段；`&'a str` / `&'a [u8]` payload 已支持）",
                            ));
                        }
                        WireShape::Leaf(kind) => {
                            let kind_tokens = kind.token_kind();
                            let slot =
                                format_ident!("__slot_tuple_{}_{}_", variant_index, element_index);
                            let store = build_leaf_store_(
                                kind,
                                &slot,
                                false,
                                &element.allocator,
                                &element.ty,
                                &alloc_ctx,
                            );
                            value_element_arms.push(quote! {
                                #element_index => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    #store
                                    #advance
                                }
                            });
                        }
                        WireShape::WrappedLeaf { container, kind } => {
                            let kind_tokens = kind.token_kind();
                            let slot =
                                format_ident!("__slot_tuple_{}_{}_", variant_index, element_index);
                            let store = build_wrapped_leaf_store_(
                                kind,
                                &slot,
                                false,
                                container,
                                &element.allocator,
                                &crate::schema_::wrapper_inner_ty_(&element.ty),
                                &alloc_ctx,
                            );
                            value_element_arms.push(quote! {
                                #element_index => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    #store
                                    #advance
                                }
                            });
                        }
                        WireShape::UserType | WireShape::WrappedUser { .. } => {
                            let context = EnumChildContext::Tuple(variant_index, element_index);
                            let child_slot = child_slot_for(context);
                            let slot =
                                format_ident!("__slot_tuple_{}_{}_", variant_index, element_index);
                            let wrap_output = match element.wire {
                                WireShape::WrappedUser { container } => {
                                    container.wrap_expr_(quote! { __output }, &element.allocator)
                                }
                                _ => quote! { __output },
                            };
                            child_tuple_arms.push(quote! {
                                (#variant_index, #element_index) => {
                                    let __action = match self.#child_slot.as_mut() {
                                        ::core::option::Option::Some(__child) => {
                                            __child.on_event(__event)?
                                        }
                                        ::core::option::Option::None => {
                                            return ::core::result::Result::Err(
                                                TrMessageError::UnexpectedToken,
                                            );
                                        }
                                    };
                                    if matches!(__action, DecodeAction::Done) {
                                        let Some(__child) = self.#child_slot.take() else {
                                            return ::core::result::Result::Err(
                                                TrMessageError::UnexpectedToken,
                                            );
                                        };
                                        let __output = match __child.finish() {
                                            ::core::result::Result::Ok(__output) => {
                                                #wrap_output
                                            }
                                            ::core::result::Result::Err(_) => {
                                                return ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                );
                                            }
                                        };
                                        self.#slot = ::core::option::Option::Some(__output);
                                        #advance
                                    } else {
                                        ::core::result::Result::Ok(__action)
                                    }
                                }
                            });
                        }
                        // P3-5c/c2b/c2c：tuple 元素是借用切片（leaf/用户类型元素），
                        // SeqEnd 后由 vec_finish_code（advance）继续下一元素/构造 tuple。
                        WireShape::BorrowedSliceLeaf { .. }
                        | WireShape::VecLeaf { .. }
                        | WireShape::VecUser { .. }
                        | WireShape::SliceUser { .. } => {
                            let ordinal = enum_payload_vec_ordinal_(
                                &vec_children,
                                EnumChildContext::Tuple(variant_index, element_index),
                            )
                            .expect("序列容器子机必须存在");
                            vec_finish_code[ordinal] = Some(advance.clone());
                        }
                        WireShape::MapLeaf { .. } | WireShape::MapUser { .. } => {
                            let ordinal = enum_payload_map_ordinal_(
                                &map_children,
                                EnumChildContext::Tuple(variant_index, element_index),
                            )
                            .expect("map 子机必须存在");
                            map_finish_code[ordinal] = Some(advance.clone());
                        }
                        WireShape::ArrayLeaf { .. }
                        | WireShape::ArrayUser { .. }
                        | WireShape::OwnedSlice { .. }
                        | WireShape::OwnedSliceUser { .. }
                        | WireShape::NestedSeq { .. }
                        | WireShape::VecMap { .. }
                        | WireShape::MapNestedSeq { .. } => {}
                    }
                }
                tuple_value_arms.push(quote! {
                    #variant_index => match __offset {
                        #(#value_element_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                });
            }
            VariantShape::Struct(struct_schema) => {
                let match_fn = format_ident!(
                    "__denco_decode_match_struct_variant_{}_{}",
                    ident,
                    variant_index
                );
                struct_field_fns.push(build_variant_match_fn_(match_fn.clone(), struct_schema));
                let fields = &struct_schema.fields;
                for field in fields {
                    if field.presence == Presence::Skipped {
                        continue;
                    }
                    let slot = format_ident!("__slot_struct_{}_{}_", variant_index, field.index);
                    let field_ty = &field.ty;
                    if enum_payload_optional_map_slot_(field) {
                        // 可选 map 的槽直接存内层 map（与 struct 字段一致）。
                        let inner = crate::schema_::strip_option_ty_(field_ty);
                        slot_decls.push(quote! {
                            #slot: ::core::option::Option<#inner>,
                        });
                    } else {
                        slot_decls.push(quote! {
                            #slot: ::core::option::Option<#field_ty>,
                        });
                    }
                    slot_inits.push(quote! {
                        #slot: ::core::option::Option::None,
                    });
                }
                payload_begin_arms.push(quote! {
                    #variant_index => {
                        self.state_ = #state_ident::StructBegin(#variant_index);
                        ::core::result::Result::Ok(DecodeAction::NeedStructBegin {
                            key_width: #tag_width,
                        })
                    }
                });
                struct_begin_arms.push(quote! {
                    #variant_index => {
                        self.seen_ = 0u64;
                        self.last_index_ = ::core::option::Option::None;
                        self.state_ = #state_ident::StructFields(#variant_index);
                        ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                    }
                });
                let mut field_dispatch: Vec<TokenStream2> = Vec::new();
                for field in fields {
                    if field.presence == Presence::Skipped {
                        continue;
                    }
                    let field_index = field.index;
                    let slot = format_ident!("__slot_struct_{}_{}_", variant_index, field_index);
                    if let Some(machine) = enum_payload_machine_for_(
                        &payload_machines,
                        EnumChildContext::StructField(variant_index, field_index),
                    ) {
                        let start_block =
                            build_enum_payload_machine_start_block_(machine, &state_ident);
                        field_dispatch.push(quote! {
                            #field_index => {
                                #start_block
                            }
                        });
                        let fill = if machine.map_slot_ {
                            quote! {
                                self.#slot = ::core::option::Option::Some(__output);
                                self.state_ = #state_ident::StructFields(#variant_index);
                                return ::core::result::Result::Ok(
                                    DecodeAction::NeedFieldOrEnd,
                                );
                            }
                        } else if machine.optional_ {
                            quote! {
                                self.#slot = ::core::option::Option::Some(
                                    ::core::option::Option::Some(__output),
                                );
                                self.state_ = #state_ident::StructFields(#variant_index);
                                return ::core::result::Result::Ok(
                                    DecodeAction::NeedFieldOrEnd,
                                );
                            }
                        } else {
                            quote! {
                                self.#slot = ::core::option::Option::Some(__output);
                                self.state_ = #state_ident::StructFields(#variant_index);
                                return ::core::result::Result::Ok(
                                    DecodeAction::NeedFieldOrEnd,
                                );
                            }
                        };
                        payload_machine_forward_arms.push(build_enum_payload_machine_forward_arm_(
                            machine,
                            &state_ident,
                            fill,
                        ));
                        if machine.optional_ {
                            payload_machine_null_arms.push(build_enum_payload_machine_null_arm_(
                                machine,
                                variant_index,
                                &state_ident,
                            ));
                        }
                        continue;
                    }
                    match field.wire {
                        // P3-5c：struct variant 字段是可即时拷贝的借用 leaf
                        // （`V { text: &'a str }`，含 `Option<&'a str>`）。
                        WireShape::BorrowedStr | WireShape::BorrowedBytes { .. } => {
                            let elem = borrowed_leaf_from_wire_(field.wire)
                                .expect("借用 leaf 形态必须可识别");
                            let kind_tokens = elem.leaf_kind_().token_kind();
                            field_dispatch.push(quote! {
                                #field_index => {
                                    self.state_ = #state_ident::StructValue(
                                        #variant_index,
                                        #field_index,
                                    );
                                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                                        kind: #kind_tokens,
                                    })
                                }
                            });
                            let store = build_borrowed_leaf_store_(field, &slot, &alloc_ctx);
                            struct_value_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    #store
                                    self.state_ = #state_ident::StructFields(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                                }
                            });
                        }
                        // P3-5c/c2a：struct variant 字段是借用切片（leaf 元素）——
                        // 累积 `Vec<T, A>`，SeqEnd 后 leak 成 `&'a [T]` /
                        // `&'a mut [T]`；复用 StructSeqBegin/OrNull/Elem 状态。
                        WireShape::BorrowedSliceLeaf { kind, mutable } => {
                            let kind_tokens = kind.token_kind();
                            let accum = format_ident!(
                                "__borrowed_struct_{}_{}_",
                                variant_index,
                                field_index
                            );
                            let alloc_kind = alloc_ctx
                                .borrowed_allocator_kind_()
                                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
                            let alloc_ty = alloc_kind.type_tokens_();
                            let alloc_expr_new = alloc_kind.alloc_value_new_();
                            let alloc_expr_self = alloc_kind.alloc_value_self_();
                            let elem_ty = crate::schema_::borrowed_slice_elem_ty_(&field.ty);
                            let optional = field.presence == Presence::Optional;
                            borrowed_seq_accum_decls.push(quote! {
                                #accum: ::abs_denco::allocator::Vec<#elem_ty, #alloc_ty>,
                            });
                            borrowed_seq_accum_inits.push(quote! {
                                #accum: ::abs_denco::allocator::Vec::new_in(#alloc_expr_new),
                            });
                            if optional {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ =
                                            #state_ident::StructSeqBeginOrNull(
                                                #variant_index,
                                                #field_index,
                                            );
                                        ::core::result::Result::Ok(
                                            DecodeAction::NeedSeqBeginOrNull,
                                        )
                                    }
                                });
                                struct_seq_null_arms.push(quote! {
                                    (#variant_index, #field_index) => {
                                        self.#slot = ::core::option::Option::Some(
                                            ::core::option::Option::None,
                                        );
                                        self.state_ =
                                            #state_ident::StructFields(#variant_index);
                                        ::core::result::Result::Ok(
                                            DecodeAction::NeedFieldOrEnd,
                                        )
                                    }
                                });
                            } else {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ = #state_ident::StructSeqBegin(
                                            #variant_index,
                                            #field_index,
                                        );
                                        ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                                    }
                                });
                            }
                            struct_seq_begin_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    self.#accum = ::abs_denco::allocator::Vec::new_in(
                                        #alloc_expr_self,
                                    );
                                    self.state_ = #state_ident::StructSeqElem(
                                        #variant_index,
                                        #field_index,
                                    );
                                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                        elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                        allow_null: false,
                                    })
                                }
                            });
                            let element_expr =
                                build_element_expr_(kind, false, &elem_ty, &alloc_ctx);
                            struct_seq_value_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    #element_expr
                                    self.#accum.push(__element);
                                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                        elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                        allow_null: false,
                                    })
                                }
                            });
                            let leaked_expr = if mutable {
                                quote! { __leaked }
                            } else {
                                quote! { &*__leaked }
                            };
                            let wrapped = if optional {
                                quote! {
                                    ::core::option::Option::Some(
                                        ::core::option::Option::Some(#leaked_expr),
                                    )
                                }
                            } else {
                                quote! { ::core::option::Option::Some(#leaked_expr) }
                            };
                            struct_seq_end_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    let __vec = ::core::mem::replace(
                                        &mut self.#accum,
                                        ::abs_denco::allocator::Vec::new_in(#alloc_expr_self),
                                    );
                                    let __boxed: ::abs_denco::allocator::Box<
                                        [#elem_ty],
                                        #alloc_ty,
                                    > = __vec.into_boxed_slice();
                                    let __leaked = ::abs_denco::allocator::Box::leak(__boxed);
                                    self.#slot = #wrapped;
                                    self.state_ = #state_ident::StructFields(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                                }
                            });
                        }
                        WireShape::VecBorrowedLeaf { .. }
                        | WireShape::ArrayBorrowedLeaf { .. }
                        | WireShape::WrappedBorrowedLeaf { .. } => {
                            return Err(Error::new_spanned(
                                &field.ty,
                                "denco derive 暂不支持 enum struct variant 字段的借用容器（`Vec<&'a str>` 等字段留后续阶段；`&'a [T]` 借用切片已支持）",
                            ));
                        }
                        WireShape::Leaf(kind) => {
                            let kind_tokens = kind.token_kind();
                            field_dispatch.push(quote! {
                                #field_index => {
                                    self.state_ = #state_ident::StructValue(
                                        #variant_index,
                                        #field_index,
                                    );
                                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                                        kind: #kind_tokens,
                                    })
                                }
                            });
                            let store = build_leaf_store_(
                                kind,
                                &slot,
                                field.presence == Presence::Optional,
                                &field.allocator,
                                &field.ty,
                                &alloc_ctx,
                            );
                            struct_value_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    #store
                                    self.state_ = #state_ident::StructFields(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                                }
                            });
                        }
                        WireShape::VecLeaf {
                            container,
                            kind,
                            elem_optional,
                        } => {
                            let kind_tokens = kind.token_kind();
                            let optional = field.presence == Presence::Optional;
                            if optional {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ =
                                            #state_ident::StructSeqBeginOrNull(
                                                #variant_index,
                                                #field_index,
                                            );
                                        ::core::result::Result::Ok(
                                            DecodeAction::NeedSeqBeginOrNull,
                                        )
                                    }
                                });
                            } else {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ = #state_ident::StructSeqBegin(
                                            #variant_index,
                                            #field_index,
                                        );
                                        ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                                    }
                                });
                            }
                            let new_expr = container.new_expr_(&field.allocator);
                            let alloc = if optional {
                                quote! {
                                    self.#slot = ::core::option::Option::Some(
                                        ::core::option::Option::Some(#new_expr),
                                    );
                                }
                            } else {
                                quote! {
                                    self.#slot = ::core::option::Option::Some(#new_expr);
                                }
                            };
                            struct_seq_begin_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    #alloc
                                    self.state_ = #state_ident::StructSeqElem(
                                        #variant_index,
                                        #field_index,
                                    );
                                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                        elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                        allow_null: #elem_optional,
                                    })
                                }
                            });
                            if optional {
                                struct_seq_null_arms.push(quote! {
                                    (#variant_index, #field_index) => {
                                        self.#slot = ::core::option::Option::Some(
                                            ::core::option::Option::None,
                                        );
                                        self.state_ =
                                            #state_ident::StructFields(#variant_index);
                                        ::core::result::Result::Ok(
                                            DecodeAction::NeedFieldOrEnd,
                                        )
                                    }
                                });
                            }
                            let element_expr = build_element_expr_(
                                kind,
                                elem_optional,
                                &crate::schema_::sequence_elem_decl_ty_(&field.ty),
                                &alloc_ctx,
                            );
                            let push_pattern = if optional {
                                quote! {
                                    ::core::option::Option::Some(
                                        ::core::option::Option::Some(__vec),
                                    )
                                }
                            } else {
                                quote! { ::core::option::Option::Some(__vec) }
                            };
                            let push_stmt =
                                container.push_stmt_(quote! { __vec }, quote! { __element });
                            struct_seq_value_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    #element_expr
                                    match self.#slot.as_mut() {
                                        #push_pattern => {
                                            #push_stmt
                                        }
                                        _ => {
                                            return ::core::result::Result::Err(
                                                TrMessageError::UnexpectedToken,
                                            );
                                        }
                                    }
                                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                        elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                        allow_null: #elem_optional,
                                    })
                                }
                            });
                            struct_seq_end_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    self.state_ = #state_ident::StructFields(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                                }
                            });
                        }
                        // P3-5c/c2c：借用切片（用户类型元素）复用统一序列状态机。
                        WireShape::VecUser { .. } | WireShape::SliceUser { .. } => {
                            let context = EnumChildContext::StructField(variant_index, field_index);
                            let ordinal = enum_payload_vec_ordinal_(&vec_children, context)
                                .expect("序列容器子机必须存在");
                            if field.presence == Presence::Optional {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ =
                                            #state_ident::PayloadSeqStart(#ordinal);
                                        ::core::result::Result::Ok(
                                            DecodeAction::NeedSeqBeginOrNull,
                                        )
                                    }
                                });
                            } else {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ =
                                            #state_ident::PayloadSeqStart(#ordinal);
                                        ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                                    }
                                });
                            }
                            vec_finish_code[ordinal] = Some(quote! {
                                self.state_ = #state_ident::StructFields(#variant_index);
                                return ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd);
                            });
                        }
                        WireShape::MapLeaf { .. } | WireShape::MapUser { .. } => {
                            let context = EnumChildContext::StructField(variant_index, field_index);
                            let ordinal = enum_payload_map_ordinal_(&map_children, context)
                                .expect("map 子机必须存在");
                            if field.presence == Presence::Optional {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ =
                                            #state_ident::PayloadMapStart(#ordinal);
                                        ::core::result::Result::Ok(
                                            DecodeAction::NeedMapBeginOrNull,
                                        )
                                    }
                                });
                            } else {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ =
                                            #state_ident::PayloadMapStart(#ordinal);
                                        ::core::result::Result::Ok(DecodeAction::NeedMapBegin)
                                    }
                                });
                            }
                            map_finish_code[ordinal] = Some(quote! {
                                self.state_ = #state_ident::StructFields(#variant_index);
                                return ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd);
                            });
                        }
                        WireShape::WrappedLeaf { container, kind } => {
                            let kind_tokens = kind.token_kind();
                            field_dispatch.push(quote! {
                                #field_index => {
                                    self.state_ = #state_ident::StructValue(
                                        #variant_index,
                                        #field_index,
                                    );
                                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                                        kind: #kind_tokens,
                                    })
                                }
                            });
                            let store = build_wrapped_leaf_store_(
                                kind,
                                &slot,
                                field.presence == Presence::Optional,
                                container,
                                &field.allocator,
                                &crate::schema_::wrapper_inner_ty_(&field.ty),
                                &alloc_ctx,
                            );
                            struct_value_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(
                                            TrMessageError::WrongType,
                                        );
                                    }
                                    #store
                                    self.state_ = #state_ident::StructFields(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                                }
                            });
                        }
                        WireShape::ArrayLeaf { .. }
                        | WireShape::ArrayUser { .. }
                        | WireShape::OwnedSlice { .. }
                        | WireShape::OwnedSliceUser { .. }
                        | WireShape::NestedSeq { .. }
                        | WireShape::VecMap { .. }
                        | WireShape::MapNestedSeq { .. } => {
                            return Err(Error::new_spanned(
                                &field.ty,
                                "denco derive 暂不支持 struct variant 字段为固定数组/owned 切片/借用容器/嵌套序列/map 序列（当前 payload 支持 Vec/序列容器、自由 map、Box/Rc/Arc 包装与借用 leaf/借用切片）",
                            ));
                        }
                        WireShape::UserType | WireShape::WrappedUser { .. } => {
                            let context = EnumChildContext::StructField(variant_index, field_index);
                            let child_slot = child_slot_for(context);
                            let wrap_output = match field.wire {
                                WireShape::WrappedUser { container } => {
                                    container.wrap_expr_(quote! { __output }, &field.allocator)
                                }
                                _ => quote! { __output },
                            };
                            if field.presence == Presence::Optional {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ = #state_ident::ChildStructOpt(
                                            #variant_index,
                                            #field_index,
                                        );
                                        match self.#child_slot.as_ref() {
                                            ::core::option::Option::Some(__child) => {
                                                ::core::result::Result::Ok(
                                                    __child.start().or_null(),
                                                )
                                            }
                                            ::core::option::Option::None => {
                                                ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                )
                                            }
                                        }
                                    }
                                });
                            } else {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ = #state_ident::ChildStruct(
                                            #variant_index,
                                            #field_index,
                                        );
                                        match self.#child_slot.as_ref() {
                                            ::core::option::Option::Some(__child) => {
                                                ::core::result::Result::Ok(__child.start())
                                            }
                                            ::core::option::Option::None => {
                                                ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                )
                                            }
                                        }
                                    }
                                });
                            }
                            if field.presence == Presence::Optional {
                                child_struct_opt_arms.push(quote! {
                                    (#variant_index, #field_index) => {
                                        if matches!(__event, TokenEvent::Null) {
                                            let _ = self.#child_slot.take();
                                            self.#slot = ::core::option::Option::Some(
                                                ::core::option::Option::None,
                                            );
                                            self.state_ = #state_ident::StructFields(
                                                #variant_index,
                                            );
                                            return ::core::result::Result::Ok(
                                                DecodeAction::NeedFieldOrEnd,
                                            );
                                        }
                                        let __action = match self.#child_slot.as_mut() {
                                            ::core::option::Option::Some(__child) => {
                                                __child.on_event(__event)?
                                            }
                                            ::core::option::Option::None => {
                                                return ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                );
                                            }
                                        };
                                        if matches!(__action, DecodeAction::Done) {
                                            let Some(__child) = self.#child_slot.take() else {
                                                return ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                );
                                            };
                                            let __output = match __child.finish() {
                                                ::core::result::Result::Ok(__output) => {
                                                    __output
                                                }
                                                ::core::result::Result::Err(_) => {
                                                    return ::core::result::Result::Err(
                                                        TrMessageError::UnexpectedToken,
                                                    );
                                                }
                                            };
                                            self.#slot = ::core::option::Option::Some(
                                                ::core::option::Option::Some(#wrap_output),
                                            );
                                            self.state_ = #state_ident::StructFields(
                                                #variant_index,
                                            );
                                            ::core::result::Result::Ok(
                                                DecodeAction::NeedFieldOrEnd,
                                            )
                                        } else {
                                            ::core::result::Result::Ok(__action)
                                        }
                                    }
                                });
                            } else {
                                child_struct_arms.push(quote! {
                                    (#variant_index, #field_index) => {
                                        let __action = match self.#child_slot.as_mut() {
                                            ::core::option::Option::Some(__child) => {
                                                __child.on_event(__event)?
                                            }
                                            ::core::option::Option::None => {
                                                return ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                );
                                            }
                                        };
                                        if matches!(__action, DecodeAction::Done) {
                                            let Some(__child) = self.#child_slot.take() else {
                                                return ::core::result::Result::Err(
                                                    TrMessageError::UnexpectedToken,
                                                );
                                            };
                                            let __output = match __child.finish() {
                                                ::core::result::Result::Ok(__output) => __output,
                                                ::core::result::Result::Err(_) => {
                                                    return ::core::result::Result::Err(
                                                        TrMessageError::UnexpectedToken,
                                                    );
                                                }
                                            };
                                            self.#slot =
                                                ::core::option::Option::Some(#wrap_output);
                                            self.state_ = #state_ident::StructFields(
                                                #variant_index,
                                            );
                                            ::core::result::Result::Ok(
                                                DecodeAction::NeedFieldOrEnd,
                                            )
                                        } else {
                                            ::core::result::Result::Ok(__action)
                                        }
                                    }
                                });
                            }
                        }
                    }
                }
                struct_field_arms.push(quote! {
                    #variant_index => {
                        let Some(__field) = #match_fn(__key) else {
                            return match self.config_.unknown {
                                UnknownPolicy::Skip => {
                                    ::core::result::Result::Ok(DecodeAction::SkipValue)
                                }
                                UnknownPolicy::Error => {
                                    ::core::result::Result::Err(
                                        TrMessageError::UnknownField,
                                    )
                                }
                            };
                        };
                        if self.seen_ & (1u64 << __field) != 0u64 {
                            match self.config_.duplicate {
                                DuplicatePolicy::Error => {
                                    return ::core::result::Result::Err(
                                        TrMessageError::DuplicateField,
                                    );
                                }
                                DuplicatePolicy::First => {
                                    return ::core::result::Result::Ok(
                                        DecodeAction::SkipValue,
                                    );
                                }
                                DuplicatePolicy::Last => {}
                            }
                        }
                        if self.config_.order == OrderPolicy::Fixed
                            && let ::core::option::Option::Some(__last) = self.last_index_
                            && __field <= __last
                        {
                            return ::core::result::Result::Err(
                                TrMessageError::OrderViolation,
                            );
                        }
                        self.last_index_ = ::core::option::Option::Some(__field);
                        self.seen_ |= 1u64 << __field;
                        match __field {
                            #(#field_dispatch)*
                            _ => ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            ),
                        }
                    }
                });
                let output_fields: Vec<TokenStream2> = fields
                    .iter()
                    .map(|field| {
                        let field_ident = &field.ident;
                        let slot =
                            format_ident!("__slot_struct_{}_{}_", variant_index, field.index);
                        match field.presence {
                            Presence::Required => quote! {
                                #field_ident: match self.#slot.take() {
                                    ::core::option::Option::Some(__value) => __value,
                                    ::core::option::Option::None => {
                                        return ::core::result::Result::Err(
                                            TrMessageError::MissingField,
                                        );
                                    }
                                },
                            },
                            Presence::Optional if enum_payload_optional_map_slot_(field) => {
                                quote! {
                                    #field_ident: self.#slot.take(),
                                }
                            }
                            Presence::Optional | Presence::Default => quote! {
                                #field_ident: self.#slot.take().unwrap_or_default(),
                            },
                            Presence::Skipped => quote! {
                                #field_ident: ::core::default::Default::default(),
                            },
                        }
                    })
                    .collect();
                struct_end_arms.push(quote! {
                    #variant_index => {
                        self.output_ = ::core::option::Option::Some(
                            #ident::#variant_ident {
                                #(#output_fields)*
                            },
                        );
                        self.state_ = #state_ident::UnionEnd;
                        ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                    }
                });
            }
        }
    }

    // payload 容器状态机的分支：序列容器（leaf / 用户类型元素）与自由 map。
    let payload_seq_start_arms =
        build_enum_payload_vec_start_arms_(&vec_children, &state_ident, &alloc_ctx);
    let payload_seq_null_arms = build_enum_payload_vec_null_arms_(&vec_children, &state_ident);
    let payload_seq_leaf_value_arms =
        build_enum_payload_vec_leaf_value_arms_(&vec_children, &alloc_ctx);
    let payload_seq_leaf_end_arms =
        build_enum_payload_vec_leaf_end_arms_(&vec_children, &vec_finish_code, &alloc_ctx);
    let payload_seq_user_arms =
        build_enum_payload_vec_user_arms_(&vec_children, &state_ident, &alloc_ctx);
    let payload_seq_next_arms = build_enum_payload_vec_next_arms_(
        &vec_children,
        &vec_finish_code,
        &state_ident,
        &alloc_ctx,
    );
    let payload_map_start_arms = build_enum_payload_map_start_arms_(&map_children, &state_ident);
    let payload_map_null_arms = build_enum_payload_map_null_arms_(&map_children, &state_ident);
    let payload_map_key_arms =
        build_enum_payload_map_key_arms_(&map_children, &state_ident, &alloc_ctx);
    let payload_map_leaf_value_arms =
        build_enum_payload_map_leaf_value_arms_(&map_children, &state_ident, &alloc_ctx);
    let payload_map_child_arms = build_enum_payload_map_child_arms_(&map_children, &state_ident);
    let payload_map_end_arms = build_enum_payload_map_end_arms_(&map_children, &map_finish_code);

    let enum_generic_params: Vec<TokenStream2> = schema
        .decode_machine_params_()
        .into_iter()
        .chain(all_generic_params.iter().cloned())
        .collect();
    let enum_generic_args: Vec<TokenStream2> = schema
        .decode_machine_args_()
        .into_iter()
        .chain(all_generic_idents.iter().map(|ident| quote! { #ident }))
        .collect();
    let provider_field_decls: Vec<TokenStream2> = provider_field_idents
        .iter()
        .zip(&provider_generic_idents)
        .map(|(field, generic)| {
            // provider 字段在「有 allocator 参数但所有分配点都是具体 allocator」
            // 的极端形状下可能不被读取；显式 allow，避免把 lint 泄漏到用户 crate。
            quote! { #[allow(dead_code)] #field: #generic, }
        })
        .collect();
    let provider_new_params: Vec<TokenStream2> = provider_param_idents
        .iter()
        .zip(&provider_generic_idents)
        .map(|(param, generic)| quote! { #param: #generic, })
        .collect();
    let provider_field_inits: Vec<TokenStream2> = provider_field_idents
        .iter()
        .zip(&provider_param_idents)
        .map(|(field, param)| quote! { #field: #param, })
        .collect();
    let entry_impl_params = schema.decode_entry_impl_params_();
    let old_entry_doc = old_entry_doc_tokens_(schema);
    // batch 7：payload 借用切片（用户类型元素 `&'l [Inner]`）的容器子机 impl 带
    // `元素类型: 'l` 谓词（`Box::leak` 要求）；父机 trait impl 需同步该约束。
    let payload_borrowed_bounds: Vec<TokenStream2> = if crate::wire_::GEN_FLAGS.enum_payload_ {
        enum_payload_sites_(enum_schema)
            .iter()
            .filter(|site| matches!(site.wire, WireShape::SliceUser { .. }))
            .filter_map(|site| {
                let (lifetime, _) = crate::schema_::borrowed_slice_ty_parts_(site.ty)?;
                let elem_ty = crate::schema_::borrowed_slice_elem_ty_(site.ty);
                Some(quote! { #elem_ty: #lifetime })
            })
            .collect()
    } else {
        Vec::new()
    };
    let entry_tokens = build_decode_entry_tokens_(
        schema,
        &decoder_ident,
        &all_child_ctor_args,
        &payload_borrowed_bounds,
    );
    let old_entry_where = &entry_tokens.old_where;
    let old_entry_body = &entry_tokens.old_body;
    let public_in_entry = &entry_tokens.public_in_entry;
    let hidden_entry = &entry_tokens.hidden_entry;
    let trait_impl_where = &entry_tokens.trait_impl_where;

    Ok(quote! {
        #(#payload_machine_definitions)*

        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum #state_ident {
            Start,
            Variant,
            PayloadValue(usize),
            PayloadSeqBegin(usize),
            PayloadSeqElem(usize),
            PayloadArrayBegin(usize),
            PayloadArrayValue(usize, usize),
            PayloadArrayEnd(usize),
            PayloadSeqStart(usize),
            PayloadSeqLeaf(usize),
            PayloadSeqNext(usize),
            PayloadSeqUser(usize),
            PayloadMapStart(usize),
            PayloadMapKey(usize),
            PayloadMapLeafValue(usize),
            PayloadMapChild(usize),
            /// batch 7：payload 容器子机已构造、`start()` 动作已返回，等待首个 token。
            PayloadMachineStart(usize),
            /// batch 7：payload 容器子机正在消费 token。
            PayloadMachineActive(usize),
            TupleBegin(usize),
            TupleValue(usize, usize),
            /// tuple variant 的 payload 数组自身的 `SeqEnd` 已请求、尚未消费。
            ///
            /// payload 是嵌套的 2 元数组：`[union SeqBegin, variant tag,
            /// payload SeqBegin, 元素..., payload SeqEnd, union SeqEnd]`。最后一个
            /// 元素完成后必须先消费 payload 自己的 `SeqEnd`，再请求 union 的
            /// `SeqEnd`；否则 `UnionEnd` 会把 payload 的 `SeqEnd` 误当成 union
            /// 结束，残留一个未消费的 `SeqEnd`（顶层解码不校验残留而掩盖问题，
            /// 嵌套在父机时会报 `UnexpectedToken`）。
            TupleEnd(usize),
            StructBegin(usize),
            StructFields(usize),
            StructValue(usize, usize),
            StructSeqBegin(usize, usize),
            StructSeqBeginOrNull(usize, usize),
            StructSeqElem(usize, usize),
            ChildNewtype(usize),
            ChildTuple(usize, usize),
            ChildStruct(usize, usize),
            ChildStructOpt(usize, usize),
            UnionEnd,
            Done,
        }

        /// 按 schema 把 enum variant 名映射为 variant 下标。
        #[allow(non_snake_case)]
        fn #variant_name_fn_ident(__name: &str) -> ::core::option::Option<usize> {
            #(#variant_name_checks)*
            ::core::option::Option::None
        }

        #[allow(non_camel_case_types)]
        struct #decoder_ident<#(#enum_generic_params),*> {
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            seen_: u64,
            last_index_: ::core::option::Option<usize>,
            output_: ::core::option::Option<#self_ty>,
            #(#provider_field_decls)*
            #(#slot_decls)*
            #(#borrowed_seq_accum_decls)*
            #(#all_child_decls)*
        }

        impl<#(#enum_generic_params),*> #decoder_ident<#(#enum_generic_args),*> {
            #[allow(clippy::too_many_arguments)]
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #(#all_child_params,)*
                #(#provider_new_params)*
            ) -> Self {
                #decoder_ident {
                    config_: config,
                    state_: #state_ident::Start,
                    seen_: 0u64,
                    last_index_: ::core::option::Option::None,
                    output_: ::core::option::Option::None,
                    #(#slot_inits)*
                    #(#borrowed_seq_accum_inits)*
                    #(#all_child_inits)*
                    #(#provider_field_inits)*
                }
            }

        }

        #[automatically_derived]
        impl<#(#enum_generic_params),*> ::abs_denco::message::TrMessageDecoder
            for #decoder_ident<#(#enum_generic_args),*>
        #trait_impl_where
        {
            type Output = #self_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                ::abs_denco::message::DecodeAction::NeedEnumHead
            }

            fn on_event(
                &mut self,
                __event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                use ::abs_denco::message::{
                    DecodeAction, DuplicatePolicy, FieldKey, OrderPolicy, TokenEvent,
                    TrMessageError, UnknownPolicy,
                };
                match (self.state_, __event) {
                    (#state_ident::Start, TokenEvent::EnumBegin { .. }) => {
                        // enum 外层包裹形状由 token 层按配置/探测吸收；parser 只
                        // 关心「这里是一个 enum」，随后请求 variant 标识。
                        self.state_ = #state_ident::Variant;
                        ::core::result::Result::Ok(DecodeAction::NeedVariantTag {
                            tag_width: #tag_width,
                        })
                    }
                    (#state_ident::Variant, TokenEvent::VariantName(__name)) => {
                        let __variant = match #variant_name_fn_ident(__name) {
                            ::core::option::Option::Some(__variant) => __variant,
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnknownVariant,
                                );
                            }
                        };
                        match __variant {
                            #(#payload_begin_arms)*
                            _ => ::core::result::Result::Err(
                                TrMessageError::UnknownVariant,
                            ),
                        }
                    }
                    (#state_ident::Variant, TokenEvent::VariantTag(__tag)) => {
                        let __variant = if false {
                            0usize
                        }
                        #(#variant_tag_arms)*
                        else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnknownVariant,
                            );
                        };
                        match __variant {
                            #(#payload_begin_arms)*
                            _ => ::core::result::Result::Err(
                                TrMessageError::UnknownVariant,
                            ),
                        }
                    }
                    (#state_ident::PayloadValue(__variant), TokenEvent::Value { kind, value }) => {
                        match __variant {
                            #(#payload_value_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::PayloadSeqBegin(__variant), TokenEvent::SeqBegin { .. }) => {
                        match __variant {
                            #(#payload_seq_begin_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::PayloadSeqElem(__variant), TokenEvent::Value { kind, value }) => {
                        match __variant {
                            #(#payload_seq_value_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::PayloadSeqElem(__variant), TokenEvent::SeqEnd) => {
                        match __variant {
                            #(#payload_seq_end_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::PayloadArrayBegin(__variant),
                        TokenEvent::SeqBegin { count },
                    ) => match __variant {
                        #(#payload_array_begin_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::PayloadArrayValue(__variant, __offset),
                        TokenEvent::Value { kind, value },
                    ) => match (__variant, __offset) {
                        #(#payload_array_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::PayloadArrayEnd(__variant), TokenEvent::SeqEnd) => {
                        match __variant {
                            #(#payload_array_end_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::PayloadSeqStart(__ordinal),
                        TokenEvent::SeqBegin { .. },
                    ) => match __ordinal {
                        #(#payload_seq_start_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::PayloadSeqStart(__ordinal), TokenEvent::Null) => {
                        match __ordinal {
                            #(#payload_seq_null_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::PayloadSeqLeaf(__ordinal),
                        TokenEvent::Value { kind, value },
                    ) => match __ordinal {
                        #(#payload_seq_leaf_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::PayloadSeqLeaf(__ordinal), TokenEvent::SeqEnd) => {
                        match __ordinal {
                            #(#payload_seq_leaf_end_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::PayloadSeqUser(__ordinal), __event) => match __ordinal {
                        #(#payload_seq_user_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::PayloadSeqNext(__ordinal), __event) => match __ordinal {
                        #(#payload_seq_next_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::PayloadMapStart(__ordinal),
                        TokenEvent::MapBegin { .. },
                    ) => match __ordinal {
                        #(#payload_map_start_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::PayloadMapStart(__ordinal), TokenEvent::Null) => {
                        match __ordinal {
                            #(#payload_map_null_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::PayloadMapKey(__ordinal),
                        TokenEvent::Value { kind, value },
                    ) => match __ordinal {
                        #(#payload_map_key_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::PayloadMapKey(__ordinal), TokenEvent::MapEnd) => {
                        match __ordinal {
                            #(#payload_map_end_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::PayloadMapLeafValue(__ordinal),
                        TokenEvent::Value { kind, value },
                    ) => match __ordinal {
                        #(#payload_map_leaf_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::PayloadMapChild(__ordinal), __event) => match __ordinal {
                        #(#payload_map_child_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::PayloadMachineStart(__ordinal), TokenEvent::Null) => {
                        match __ordinal {
                            #(#payload_machine_null_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::PayloadMachineStart(__ordinal)
                        | #state_ident::PayloadMachineActive(__ordinal),
                        __event,
                    ) => match __ordinal {
                        #(#payload_machine_forward_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::TupleBegin(__variant), TokenEvent::SeqBegin { count }) => {
                        match __variant {
                            #(#tuple_begin_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::TupleValue(__variant, __offset),
                        TokenEvent::Value { kind, value },
                    ) => match __variant {
                        #(#tuple_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::TupleEnd(_), TokenEvent::SeqEnd) => {
                        // payload tuple 的 `SeqEnd` 已消费；接下来请求 enum 的
                        // `EnumEnd`（由 `UnionEnd` 臂处理并结束本子机）。
                        self.state_ = #state_ident::UnionEnd;
                        ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                    }
                    (#state_ident::StructBegin(__variant), TokenEvent::StructBegin { .. }) => {
                        match __variant {
                            #(#struct_begin_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::StructFields(__variant), TokenEvent::FieldKey(__key)) => {
                        match __variant {
                            #(#struct_field_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::StructValue(__variant, __field),
                        TokenEvent::Value { kind, value },
                    ) => match (__variant, __field) {
                        #(#struct_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::StructSeqBegin(__variant, __field)
                        | #state_ident::StructSeqBeginOrNull(__variant, __field),
                        TokenEvent::SeqBegin { .. },
                    ) => match (__variant, __field) {
                        #(#struct_seq_begin_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::StructSeqBeginOrNull(__variant, __field),
                        TokenEvent::Null,
                    ) => match (__variant, __field) {
                        #(#struct_seq_null_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::StructSeqElem(__variant, __field),
                        TokenEvent::Value { kind, value },
                    ) => match (__variant, __field) {
                        #(#struct_seq_value_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::StructSeqElem(__variant, __field),
                        TokenEvent::SeqEnd,
                    ) => match (__variant, __field) {
                        #(#struct_seq_end_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::StructFields(__variant), TokenEvent::StructEnd) => {
                        match __variant {
                            #(#struct_end_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::ChildNewtype(__variant), __event) => match __variant {
                        #(#child_newtype_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::ChildTuple(__variant, __element),
                        __event,
                    ) => match (__variant, __element) {
                        #(#child_tuple_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::ChildStruct(__variant, __field),
                        __event,
                    ) => match (__variant, __field) {
                        #(#child_struct_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (
                        #state_ident::ChildStructOpt(__variant, __field),
                        __event,
                    ) => match (__variant, __field) {
                        #(#child_struct_opt_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    (#state_ident::UnionEnd, TokenEvent::EnumEnd) => {
                        self.state_ = #state_ident::Done;
                        ::core::result::Result::Ok(DecodeAction::Done)
                    }
                    _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                }
            }

            fn finish(mut self) -> ::core::result::Result<#self_ty, Self> {
                match self.output_.take() {
                    ::core::option::Option::Some(__output) => {
                        ::core::result::Result::Ok(__output)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }

        impl<#(#entry_impl_params),*> #self_ty {
            #old_entry_doc
            #[automatically_derived]
            pub fn #decoder_name(
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                + use<#(#user_generic_args),*>
            #old_entry_where
            {
                #old_entry_body
            }

            #public_in_entry
            #hidden_entry
        }

        #(#struct_field_fns)*
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// enum payload 容器（序列容器 / 自由 map / 包装容器）的辅助生成
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成把 `value: ValueRef` 落进「单值包装容器叶子槽」的语句（enum payload 用）。
///
/// `optional` 为真时（struct variant 字段 `Option<Box<T>>`）null 落 `Some(None)`；
/// `inner_ty` 是包装容器内部的叶子声明类型（`Box<T>` 的 `T`），用于 `String<A>`
/// 的 provider 构造。
fn build_wrapped_leaf_store_(
    kind: LeafKind,
    slot: &Ident,
    optional: bool,
    wrapper: crate::schema_::WrapperKind,
    allocator: &AllocatorKind,
    inner_ty: &Type,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    let wrap_expr = wrapper.wrap_expr_(quote! { __value }, allocator);
    if kind == LeafKind::Unit {
        if optional {
            return quote! {
                self.#slot = match value {
                    ::abs_denco::message::ValueRef::Null => {
                        ::core::option::Option::Some(::core::option::Option::None)
                    }
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                };
            };
        }
        return quote! {
            self.#slot = match value {
                ::abs_denco::message::ValueRef::Null => {
                    let __value = ();
                    ::core::option::Option::Some(#wrap_expr)
                }
                _ => {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
            };
        };
    }
    let variant = kind.value_variant();
    let value_expr = leaf_value_expr_(kind, inner_ty, quote! { __payload }, alloc_ctx);
    if optional {
        return quote! {
            self.#slot = match value {
                ::abs_denco::message::ValueRef::Null => {
                    ::core::option::Option::Some(::core::option::Option::None)
                }
                #variant(__payload) => {
                    let __value = #value_expr;
                    ::core::option::Option::Some(::core::option::Option::Some(#wrap_expr))
                }
                _ => {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
            };
        };
    }
    quote! {
        self.#slot = match value {
            #variant(__payload) => {
                let __value = #value_expr;
                ::core::option::Option::Some(#wrap_expr)
            }
            _ => {
                return ::core::result::Result::Err(TrMessageError::WrongType);
            }
        };
    }
}

/// 生成序列容器「创建用户类型元素子机并请求下一个元素」的代码片段。
fn build_enum_payload_vec_need_elem_(
    child: &EnumPayloadVecChildDec,
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    let Some(user) = &child.user else {
        return quote! {};
    };
    let child_slot = &user.child_slot;
    let factory_slot = &user.factory_slot;
    let ordinal = child.ordinal;
    let elem_optional = child.elem_optional;
    let provider_arg = child_factory_provider_arg_(&user.user_ty, alloc_ctx);
    quote! {
        self.#child_slot = ::core::option::Option::Some(
            (self.#factory_slot)(#provider_arg, &self.config_),
        );
        let Some(__child) = self.#child_slot.as_ref() else {
            return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
        };
        let Some(__elem) = __child.start().elem_kind() else {
            return ::core::result::Result::Err(
                ::abs_denco::message::TrMessageError::UnexpectedToken,
            );
        };
        self.state_ = #state_ident::PayloadSeqNext(#ordinal);
        return ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
            elem: __elem,
            allow_null: #elem_optional,
        });
    }
}

/// 生成 enum payload 序列容器的 `SeqBegin` 分支（构造容器与首个元素请求）。
fn build_enum_payload_vec_start_arms_(
    vec_children: &[EnumPayloadVecChildDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_children {
        let ordinal = child.ordinal;
        let slot = enum_payload_slot_ident_(child.context);
        // P3-5c/c2b/c2c：借用切片在 SeqBegin 时初始化累积缓冲；元素是 leaf 时
        // 进入 `PayloadSeqLeaf`，元素是用户类型时创建子机进入 `PayloadSeqUser`。
        if let Some(borrowed) = &child.borrowed {
            let accum = &borrowed.accum;
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_expr_self = alloc_kind.alloc_value_self_();
            let need_elem = match &child.user {
                None => {
                    let kind = child.kind.expect("借用切片元素必须是 leaf");
                    let kind_tokens = kind.token_kind();
                    quote! {
                        self.state_ = #state_ident::PayloadSeqLeaf(#ordinal);
                        ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                            elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                            allow_null: false,
                        })
                    }
                }
                Some(_) => build_enum_payload_vec_need_elem_(child, state_ident, alloc_ctx),
            };
            arms.push(quote! {
                #ordinal => {
                    self.#accum = ::abs_denco::allocator::Vec::new_in(#alloc_expr_self);
                    #need_elem
                }
            });
            continue;
        }
        let new_expr = child.container.new_expr_(&child.allocator);
        let alloc = if child.optional {
            quote! {
                self.#slot = ::core::option::Option::Some(
                    ::core::option::Option::Some(#new_expr),
                );
            }
        } else {
            quote! {
                self.#slot = ::core::option::Option::Some(#new_expr);
            }
        };
        let need_elem = match &child.user {
            None => {
                let kind = child.kind.expect("leaf 序列容器必须有元素 kind");
                let kind_tokens = kind.token_kind();
                let elem_optional = child.elem_optional;
                quote! {
                    self.state_ = #state_ident::PayloadSeqLeaf(#ordinal);
                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                        elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                        allow_null: #elem_optional,
                    })
                }
            }
            Some(_) => build_enum_payload_vec_need_elem_(child, state_ident, alloc_ctx),
        };
        arms.push(quote! {
            #ordinal => {
                #alloc
                #need_elem
            }
        });
    }
    arms
}

/// 生成 `Option<Vec<...>>` struct variant 字段的显式 null 分支（`SeqBeginOrNull`）。
fn build_enum_payload_vec_null_arms_(
    vec_children: &[EnumPayloadVecChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_children {
        if !child.optional {
            continue;
        }
        let EnumChildContext::StructField(variant, _) = child.context else {
            continue;
        };
        let ordinal = child.ordinal;
        let slot = enum_payload_slot_ident_(child.context);
        arms.push(quote! {
            #ordinal => {
                self.#slot = ::core::option::Option::Some(::core::option::Option::None);
                self.state_ = #state_ident::StructFields(#variant);
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    arms
}

/// 生成 enum payload 序列容器 leaf 元素的 value 分支。
fn build_enum_payload_vec_leaf_value_arms_(
    vec_children: &[EnumPayloadVecChildDec],
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_children {
        let Some(kind) = child.kind else {
            continue;
        };
        let ordinal = child.ordinal;
        let slot = enum_payload_slot_ident_(child.context);
        let kind_tokens = kind.token_kind();
        let elem_optional = child.elem_optional;
        let element_expr = build_element_expr_(kind, elem_optional, &child.elem_ty, alloc_ctx);
        // P3-5c/c2b：借用切片（tuple 元素）把元素 push 到累积缓冲。
        if let Some(borrowed) = &child.borrowed {
            let accum = &borrowed.accum;
            arms.push(quote! {
                #ordinal => {
                    if kind != #kind_tokens {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                    #element_expr
                    self.#accum.push(__element);
                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                        elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                        allow_null: false,
                    })
                }
            });
            continue;
        }
        let push_stmt = child
            .container
            .push_stmt_(quote! { __vec }, quote! { __element });
        let push_pattern = if child.optional {
            quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
        } else {
            quote! { ::core::option::Option::Some(__vec) }
        };
        arms.push(quote! {
            #ordinal => {
                if kind != #kind_tokens {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
                #element_expr
                match self.#slot.as_mut() {
                    #push_pattern => {
                        #push_stmt
                    }
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
                    }
                }
                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                    elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                    allow_null: #elem_optional,
                })
            }
        });
    }
    arms
}

/// 生成 enum payload 序列容器 leaf 元素的 `SeqEnd` 分支（收尾）。
fn build_enum_payload_vec_leaf_end_arms_(
    vec_children: &[EnumPayloadVecChildDec],
    finish_codes: &[Option<TokenStream2>],
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_children {
        if child.kind.is_none() {
            continue;
        }
        let ordinal = child.ordinal;
        let finish = finish_codes[ordinal]
            .clone()
            .expect("序列容器收尾代码必须已填充");
        // P3-5c/c2b：借用切片（tuple 元素）在 SeqEnd 时 leak 并写入元素槽。
        if let Some(borrowed) = &child.borrowed {
            let slot = enum_payload_slot_ident_(child.context);
            let accum = &borrowed.accum;
            let elem_ty = &child.elem_ty;
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_ty = alloc_kind.type_tokens_();
            let alloc_expr_self = alloc_kind.alloc_value_self_();
            let leaked_expr = if borrowed.mutable {
                quote! { __leaked }
            } else {
                quote! { &*__leaked }
            };
            arms.push(quote! {
                #ordinal => {
                    let __vec = ::core::mem::replace(
                        &mut self.#accum,
                        ::abs_denco::allocator::Vec::new_in(#alloc_expr_self),
                    );
                    let __boxed: ::abs_denco::allocator::Box<[#elem_ty], #alloc_ty> =
                        __vec.into_boxed_slice();
                    let __leaked = ::abs_denco::allocator::Box::leak(__boxed);
                    self.#slot = ::core::option::Option::Some(#leaked_expr);
                    #finish
                }
            });
            continue;
        }
        arms.push(quote! {
            #ordinal => {
                #finish
            }
        });
    }
    arms
}

/// 生成 enum payload 序列容器（用户类型元素）的 `PayloadSeqUser` 分支。
fn build_enum_payload_vec_user_arms_(
    vec_children: &[EnumPayloadVecChildDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_children {
        let Some(user) = &child.user else {
            continue;
        };
        let ordinal = child.ordinal;
        let slot = enum_payload_slot_ident_(child.context);
        let child_slot = &user.child_slot;
        let need_elem = build_enum_payload_vec_need_elem_(child, state_ident, alloc_ctx);
        let push_pattern = if child.optional {
            quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
        } else {
            quote! { ::core::option::Option::Some(__vec) }
        };
        let push_value = if child.elem_optional {
            child.container.push_stmt_(
                quote! { __vec },
                quote! { ::core::option::Option::Some(__output) },
            )
        } else {
            child
                .container
                .push_stmt_(quote! { __vec }, quote! { __output })
        };
        // P3-5c/c2c：借用切片（用户类型元素）把元素 push 到累积缓冲，而不是容器槽。
        let push_block = if let Some(borrowed) = &child.borrowed {
            let accum = &borrowed.accum;
            quote! { self.#accum.push(__output); }
        } else {
            quote! {
                match self.#slot.as_mut() {
                    #push_pattern => {
                        #push_value
                    }
                    _ => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                }
            }
        };
        arms.push(quote! {
            #ordinal => {
                let __action = match self.#child_slot.as_mut() {
                    ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                if matches!(__action, DecodeAction::Done) {
                    let Some(__child) = self.#child_slot.take() else {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    };
                    let __output = match __child.finish() {
                        ::core::result::Result::Ok(__output) => __output,
                        ::core::result::Result::Err(_) => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    #push_block
                    #need_elem
                }
                ::core::result::Result::Ok(__action)
            }
        });
    }
    arms
}

/// 生成 enum payload 序列容器（用户类型元素）的 `PayloadSeqNext` 分支。
fn build_enum_payload_vec_next_arms_(
    vec_children: &[EnumPayloadVecChildDec],
    finish_codes: &[Option<TokenStream2>],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_children {
        let Some(user) = &child.user else {
            continue;
        };
        let ordinal = child.ordinal;
        let slot = enum_payload_slot_ident_(child.context);
        let child_slot = &user.child_slot;
        let finish = finish_codes[ordinal]
            .clone()
            .expect("序列容器收尾代码必须已填充");
        // P3-5c/c2c：借用切片（用户类型元素）在 SeqEnd 时先 leak 写入目标槽，
        // 再执行收尾代码（构造 variant / 推进 tuple / 回 struct 字段）。
        let end_action = if let Some(borrowed) = &child.borrowed {
            let accum = &borrowed.accum;
            let elem_ty = &child.elem_ty;
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_ty = alloc_kind.type_tokens_();
            let alloc_expr_self = alloc_kind.alloc_value_self_();
            let leaked_expr = if borrowed.mutable {
                quote! { __leaked }
            } else {
                quote! { &*__leaked }
            };
            let wrapped = if child.optional {
                quote! {
                    ::core::option::Option::Some(
                        ::core::option::Option::Some(#leaked_expr),
                    )
                }
            } else {
                quote! { ::core::option::Option::Some(#leaked_expr) }
            };
            quote! {
                let __vec = ::core::mem::replace(
                    &mut self.#accum,
                    ::abs_denco::allocator::Vec::new_in(#alloc_expr_self),
                );
                let __boxed: ::abs_denco::allocator::Box<[#elem_ty], #alloc_ty> =
                    __vec.into_boxed_slice();
                let __leaked = ::abs_denco::allocator::Box::leak(__boxed);
                self.#slot = #wrapped;
                #finish
            }
        } else {
            finish
        };
        let need_elem = build_enum_payload_vec_need_elem_(child, state_ident, alloc_ctx);
        let push_pattern = if child.optional {
            quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
        } else {
            quote! { ::core::option::Option::Some(__vec) }
        };
        let push_none = child
            .container
            .push_stmt_(quote! { __vec }, quote! { ::core::option::Option::None });
        let null_arm = if child.elem_optional {
            quote! {
                let _ = self.#child_slot.take();
                match self.#slot.as_mut() {
                    #push_pattern => {
                        #push_none
                    }
                    _ => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                }
                #need_elem
            }
        } else {
            quote! {
                let _ = self.#child_slot.take();
                return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
            }
        };
        arms.push(quote! {
            #ordinal => {
                if matches!(__event, TokenEvent::SeqEnd) {
                    let _ = self.#child_slot.take();
                    #end_action
                }
                if matches!(__event, TokenEvent::Null) {
                    #null_arm
                }
                let __action = match self.#child_slot.as_mut() {
                    ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                self.state_ = #state_ident::PayloadSeqUser(#ordinal);
                ::core::result::Result::Ok(__action)
            }
        });
    }
    arms
}

/// 生成 enum payload 自由 map 的 `MapBegin` 分支（构造空 map 并请求首个 entry）。
fn build_enum_payload_map_start_arms_(
    map_children: &[EnumPayloadMapChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    map_children
        .iter()
        .map(|child| {
            let ordinal = child.ordinal;
            let slot = enum_payload_slot_ident_(child.context);
            let new_expr = child.container.new_expr_();
            let key_tokens = child.key.token_kind();
            quote! {
                #ordinal => {
                    self.#slot = ::core::option::Option::Some(#new_expr);
                    self.state_ = #state_ident::PayloadMapKey(#ordinal);
                    ::core::result::Result::Ok(DecodeAction::NeedEntryOrEnd {
                        key: #key_tokens,
                    })
                }
            }
        })
        .collect()
}

/// 生成 `Option<map>` struct variant 字段的显式 null 分支（`MapBeginOrNull`）。
fn build_enum_payload_map_null_arms_(
    map_children: &[EnumPayloadMapChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in map_children {
        if !child.optional {
            continue;
        }
        let EnumChildContext::StructField(variant, _) = child.context else {
            continue;
        };
        let ordinal = child.ordinal;
        let slot = enum_payload_slot_ident_(child.context);
        arms.push(quote! {
            #ordinal => {
                self.#slot = ::core::option::Option::None;
                self.state_ = #state_ident::StructFields(#variant);
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    arms
}

/// 生成 enum payload 自由 map 的 key 事件分支（落 key 并请求 value）。
fn build_enum_payload_map_key_arms_(
    map_children: &[EnumPayloadMapChildDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in map_children {
        let ordinal = child.ordinal;
        let key_slot = &child.key_slot;
        let key_tokens = child.key.token_kind();
        let key_store = build_leaf_store_(
            child.key,
            key_slot,
            false,
            &AllocatorKind::None,
            &child.key_ty,
            alloc_ctx,
        );
        match child.value {
            Some(value_kind) => {
                let value_tokens = value_kind.token_kind();
                arms.push(quote! {
                    #ordinal => {
                        if kind != #key_tokens {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                        #key_store
                        self.state_ = #state_ident::PayloadMapLeafValue(#ordinal);
                        ::core::result::Result::Ok(DecodeAction::NeedValue {
                            kind: #value_tokens,
                        })
                    }
                });
            }
            None => {
                let Some(user) = &child.user else {
                    continue;
                };
                let child_slot = &user.child_slot;
                let factory_slot = &user.factory_slot;
                let provider_arg = child_factory_provider_arg_(&user.user_ty, alloc_ctx);
                arms.push(quote! {
                    #ordinal => {
                        if kind != #key_tokens {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                        #key_store
                        self.#child_slot = ::core::option::Option::Some(
                            (self.#factory_slot)(#provider_arg, &self.config_),
                        );
                        let Some(__child) = self.#child_slot.as_ref() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        let __action = __child.start();
                        self.state_ = #state_ident::PayloadMapChild(#ordinal);
                        ::core::result::Result::Ok(__action)
                    }
                });
            }
        }
    }
    arms
}

/// 生成 enum payload 自由 map 的 leaf value 事件分支（插入 entry）。
fn build_enum_payload_map_leaf_value_arms_(
    map_children: &[EnumPayloadMapChildDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in map_children {
        let Some(value_kind) = child.value else {
            continue;
        };
        let ordinal = child.ordinal;
        let slot = enum_payload_slot_ident_(child.context);
        let key_slot = &child.key_slot;
        let key_tokens = child.key.token_kind();
        let value_tokens = value_kind.token_kind();
        let insert =
            child
                .container
                .insert_stmt_(quote! { __map }, quote! { __key }, quote! { __value });
        let value_expr =
            leaf_value_expr_(value_kind, &child.value_ty, quote! { __payload }, alloc_ctx);
        let conversion = if value_kind == LeafKind::Unit {
            quote! {
                match value {
                    ::abs_denco::message::ValueRef::Null => (),
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                }
            }
        } else {
            let variant = value_kind.value_variant();
            quote! {
                match value {
                    #variant(__payload) => #value_expr,
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                }
            }
        };
        arms.push(quote! {
            #ordinal => {
                if kind != #value_tokens {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
                let __value = #conversion;
                let __key = match self.#key_slot.take() {
                    ::core::option::Option::Some(__key) => __key,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                match self.#slot.as_mut() {
                    ::core::option::Option::Some(__map) => {
                        #insert
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                }
                self.state_ = #state_ident::PayloadMapKey(#ordinal);
                ::core::result::Result::Ok(DecodeAction::NeedEntryOrEnd {
                    key: #key_tokens,
                })
            }
        });
    }
    arms
}

/// 生成 enum payload 自由 map 的用户类型 value 事件分支（子机 Done 后插入 entry）。
fn build_enum_payload_map_child_arms_(
    map_children: &[EnumPayloadMapChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in map_children {
        let Some(user) = &child.user else {
            continue;
        };
        let ordinal = child.ordinal;
        let slot = enum_payload_slot_ident_(child.context);
        let key_slot = &child.key_slot;
        let child_slot = &user.child_slot;
        let key_tokens = child.key.token_kind();
        let insert =
            child
                .container
                .insert_stmt_(quote! { __map }, quote! { __key }, quote! { __output });
        arms.push(quote! {
            #ordinal => {
                let __action = match self.#child_slot.as_mut() {
                    ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                if matches!(__action, DecodeAction::Done) {
                    let Some(__child) = self.#child_slot.take() else {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    };
                    let __output = match __child.finish() {
                        ::core::result::Result::Ok(__output) => __output,
                        ::core::result::Result::Err(_) => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    let __key = match self.#key_slot.take() {
                        ::core::option::Option::Some(__key) => __key,
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    match self.#slot.as_mut() {
                        ::core::option::Option::Some(__map) => {
                            #insert
                        }
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    }
                    self.state_ = #state_ident::PayloadMapKey(#ordinal);
                    return ::core::result::Result::Ok(DecodeAction::NeedEntryOrEnd {
                        key: #key_tokens,
                    });
                }
                ::core::result::Result::Ok(__action)
            }
        });
    }
    arms
}

/// 生成 enum payload 自由 map 的 `MapEnd` 分支（收尾）。
fn build_enum_payload_map_end_arms_(
    map_children: &[EnumPayloadMapChildDec],
    finish_codes: &[Option<TokenStream2>],
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in map_children {
        let ordinal = child.ordinal;
        let finish = finish_codes[ordinal]
            .clone()
            .expect("map 容器收尾代码必须已填充");
        arms.push(quote! {
            #ordinal => {
                #finish
            }
        });
    }
    arms
}

/// 生成序列元素值构造的代码片段（`ValueRef` → 元素类型并落 `__element`）。
///
/// `elem_ty` 是元素声明类型（`Vec<String<A>>` 的 `String<A>`），用于 `String<A>`
/// 的 provider 构造。
fn build_element_expr_(
    kind: LeafKind,
    elem_optional: bool,
    elem_ty: &Type,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    let variant = kind.value_variant();
    if kind == LeafKind::Unit {
        if elem_optional {
            return quote! {
                let __element = match value {
                    ::abs_denco::message::ValueRef::Null => ::core::option::Option::None,
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                };
            };
        }
        return quote! {
            let __element = match value {
                ::abs_denco::message::ValueRef::Null => (),
                _ => {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
            };
        };
    }
    let value_expr = leaf_value_expr_(kind, elem_ty, quote! { __payload }, alloc_ctx);
    if elem_optional {
        return quote! {
            let __element = match value {
                ::abs_denco::message::ValueRef::Null => ::core::option::Option::None,
                #variant(__payload) => {
                    ::core::option::Option::Some(#value_expr)
                }
                _ => {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
            };
        };
    }
    quote! {
        let __element = match value {
            #variant(__payload) => #value_expr,
            _ => {
                return ::core::result::Result::Err(TrMessageError::WrongType);
            }
        };
    }
}

/// 生成 struct variant 的字段 key 匹配函数。
fn build_variant_match_fn_(fn_ident: Ident, struct_schema: &StructSchema) -> TokenStream2 {
    let MatchArms { name, tag, index } = build_match_arms_(&struct_schema.fields);
    quote! {
        /// 按 schema 把 struct variant 的 `FieldKey` 映射为字段下标。
        #[allow(non_snake_case)]
        fn #fn_ident(
            __key: ::abs_denco::message::FieldKey<'_>,
        ) -> ::core::option::Option<usize> {
            match __key {
                ::abs_denco::message::FieldKey::Name(__text) => {
                    #(#name)*
                    ::core::option::Option::None
                }
                ::abs_denco::message::FieldKey::Tag(__tag) => {
                    #(#tag)*
                    ::core::option::Option::None
                }
                ::abs_denco::message::FieldKey::Index(__index) => {
                    #(#index)*
                    ::core::option::Option::None
                }
            }
        }
    }
}

/// 生成 struct 的 `Vec<用户类型>` 字段的「请求下一个元素」helper 方法。
fn build_vec_elem_helper_(
    _child: &StructVecChildDec,
    _state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    let helper_ident = format_ident!("__denco_elem_field_{}", _child.field_index);
    let child_slot = &_child.child_slot;
    let factory_slot = &_child.factory_slot;
    let elem_optional = _child.elem_optional;
    let provider_arg = child_factory_provider_arg_(&_child.user_ty, alloc_ctx);
    quote! {
        fn #helper_ident(
            &mut self,
        ) -> ::core::result::Result<
            ::abs_denco::message::DecodeAction,
            ::abs_denco::message::TrMessageError,
        > {
            self.#child_slot =
                ::core::option::Option::Some((self.#factory_slot)(#provider_arg, &self.config_));
            let Some(__child) = self.#child_slot.as_ref() else {
                return ::core::result::Result::Err(
                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                );
            };
            let Some(__elem) = __child.start().elem_kind() else {
                return ::core::result::Result::Err(
                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                );
            };
            ::core::result::Result::Ok(
                ::abs_denco::message::DecodeAction::NeedElemOrEnd {
                    elem: __elem,
                    allow_null: #elem_optional,
                },
            )
        }
    }
}

/// 生成 `Vec<用户类型>` 字段的序列头分支：分配缓冲并请求首元素。
fn build_vec_seq_begin_arms_(
    vec_children: &[StructVecChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_children {
        let field_index = child.field_index;
        let slot = format_ident!("__slot_{}_", field_index);
        let helper_ident = format_ident!("__denco_elem_field_{}", field_index);
        let new_expr = child.container.new_expr_(&child.allocator);
        let alloc = if child.field_optional {
            quote! {
                self.#slot = ::core::option::Option::Some(
                    ::core::option::Option::Some(#new_expr),
                );
            }
        } else {
            quote! {
                self.#slot = ::core::option::Option::Some(#new_expr);
            }
        };
        arms.push(quote! {
            #field_index => {
                #alloc
                let __action = self.#helper_ident()?;
                self.state_ = #state_ident::SeqUserAwaitNext(#field_index);
                ::core::result::Result::Ok(__action)
            }
        });
    }
    arms
}

/// 生成 `Option<Vec<用户类型>>` 字段元素位置的显式 null 分支。
fn build_vec_seq_null_arms_(
    vec_children: &[StructVecChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_children {
        if !child.field_optional {
            continue;
        }
        let field_index = child.field_index;
        let slot = format_ident!("__slot_{}_", field_index);
        arms.push(quote! {
            #field_index => {
                self.#slot = ::core::option::Option::Some(::core::option::Option::None);
                self.state_ = #state_ident::Fields;
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    arms
}

/// 生成 `SeqUser`（子机已激活）状态的事件处理：路由子机、Done 后 push 元素并
/// 为下一个元素做形状发现（进入 `SeqUserAwaitNext`）。
fn build_vec_seq_user_arms_(
    vec_children: &[StructVecChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_children {
        let field_index = child.field_index;
        let slot = format_ident!("__slot_{}_", field_index);
        let child_slot = &child.child_slot;
        let helper_ident = format_ident!("__denco_elem_field_{}", field_index);
        let push_pattern = if child.field_optional {
            quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
        } else {
            quote! { ::core::option::Option::Some(__vec) }
        };
        let push_value_stmt = if child.elem_optional {
            child.container.push_stmt_(
                quote! { __vec },
                quote! { ::core::option::Option::Some(__output) },
            )
        } else {
            child
                .container
                .push_stmt_(quote! { __vec }, quote! { __output })
        };
        arms.push(quote! {
            #field_index => {
                let __action = match self.#child_slot.as_mut() {
                    ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                if matches!(__action, DecodeAction::Done) {
                    let Some(__child) = self.#child_slot.take() else {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    };
                    let __output = match __child.finish() {
                        ::core::result::Result::Ok(__output) => __output,
                        ::core::result::Result::Err(_) => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    match self.#slot.as_mut() {
                        #push_pattern => {
                            #push_value_stmt
                        }
                        _ => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    }
                    let __action = self.#helper_ident()?;
                    self.state_ = #state_ident::SeqUserAwaitNext(#field_index);
                    return ::core::result::Result::Ok(__action);
                }
                ::core::result::Result::Ok(__action)
            }
        });
    }
    arms
}

/// 生成 `SeqUserAwaitNext` 状态的事件处理：子机已为「下一个元素」做形状发现，
/// 但还没有吃到任何事件——此时 `SeqEnd` 才是外层序列结束。
fn build_vec_seq_user_next_arms_(
    vec_children: &[StructVecChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_children {
        let field_index = child.field_index;
        let slot = format_ident!("__slot_{}_", field_index);
        let child_slot = &child.child_slot;
        let helper_ident = format_ident!("__denco_elem_field_{}", field_index);
        let push_pattern = if child.field_optional {
            quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
        } else {
            quote! { ::core::option::Option::Some(__vec) }
        };
        let push_none_stmt = child
            .container
            .push_stmt_(quote! { __vec }, quote! { ::core::option::Option::None });
        let null_arm = if child.elem_optional {
            quote! {
                let _ = self.#child_slot.take();
                match self.#slot.as_mut() {
                    #push_pattern => {
                        #push_none_stmt
                    }
                    _ => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                }
                let __action = self.#helper_ident()?;
                self.state_ = #state_ident::SeqUserAwaitNext(#field_index);
                return ::core::result::Result::Ok(__action);
            }
        } else {
            quote! {
                let _ = self.#child_slot.take();
                return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
            }
        };
        arms.push(quote! {
            #field_index => {
                if matches!(__event, TokenEvent::SeqEnd) {
                    let _ = self.#child_slot.take();
                    self.state_ = #state_ident::Fields;
                    return ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd);
                }
                if matches!(__event, TokenEvent::Null) {
                    #null_arm
                }
                let __action = match self.#child_slot.as_mut() {
                    ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                self.state_ = #state_ident::SeqUser(#field_index);
                ::core::result::Result::Ok(__action)
            }
        });
    }
    arms
}

/// 生成数组字段的序列头分支：校验定长并请求首元素。
fn build_array_begin_arms_(
    arrays: &[(usize, Ident, Type, usize, LeafKind)],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    arrays
        .iter()
        .map(|(field_index, slot, _elem_ty, len, kind)| {
            let kind_tokens = kind.token_kind();
            quote! {
                #field_index => {
                    if let ::core::option::Option::Some(__count) = count
                        && __count != #len
                    {
                        return ::core::result::Result::Err(TrMessageError::CountMismatch);
                    }
                    self.#slot =
                        ::core::array::from_fn(|_| ::core::option::Option::None);
                    if #len == 0usize {
                        self.state_ = #state_ident::ArrayEnd(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedSeqEnd,
                        );
                    }
                    self.state_ = #state_ident::ArrayValue(#field_index, 0usize);
                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                        kind: #kind_tokens,
                    })
                }
            }
        })
        .collect()
}

/// 生成数组元素值分支：落槽并推进到下一个位置或数组结束。
fn build_array_value_arms_(
    arrays: &[(usize, Ident, Type, usize, LeafKind)],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for (field_index, slot, elem_ty, len, kind) in arrays {
        let kind_tokens = kind.token_kind();
        // P3-5b：借用数组元素（元素声明类型是引用）用 arena 拷贝。
        let value_expr = array_elem_value_expr_(*kind, elem_ty, alloc_ctx);
        let conversion = if *kind == LeafKind::Unit {
            quote! {
                match value {
                    ::abs_denco::message::ValueRef::Null => (),
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                }
            }
        } else {
            let variant = kind.value_variant();
            quote! {
                match value {
                    #variant(__payload) => #value_expr,
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                }
            }
        };
        for offset in 0usize..*len {
            let advance = if offset + 1usize < *len {
                quote! {
                    self.state_ = #state_ident::ArrayValue(#field_index, #offset + 1usize);
                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                        kind: #kind_tokens,
                    })
                }
            } else {
                quote! {
                    self.state_ = #state_ident::ArrayEnd(#field_index);
                    ::core::result::Result::Ok(DecodeAction::NeedSeqEnd)
                }
            };
            arms.push(quote! {
                (#field_index, #offset) => {
                    if kind != #kind_tokens {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                    let __value = #conversion;
                    match self.#slot.get_mut(#offset) {
                        ::core::option::Option::Some(__slot) => {
                            *__slot = ::core::option::Option::Some(__value);
                        }
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    }
                    #advance
                }
            });
        }
    }
    arms
}

/// 生成数组结束分支：把槽里的元素装配成数组并回到字段循环。
fn build_array_end_arms_(
    arrays: &[(usize, Ident, Type, usize, LeafKind)],
    fields: &[FieldSchema],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    arrays
        .iter()
        .map(|(field_index, slot, elem_ty, len, _kind)| {
            let value_slot = format_ident!("__slot_{}_", field_index);
            let present = optional_container_wrap_(fields, *field_index, quote! { __array });
            // 借用 `&'a mut [u8]` 元素没有 `Default` 值：正常情况下每个位置都会被
            // 请求并填充（wire count 必须恰为 N），缺失只可能来自 token 层违约，
            // 因此用 `unreachable!` 兜底而不是 panic 在 `Default` 上（共享借用
            // `&'a str` / `&'a [u8]` 仍走 `Default::default()`）。
            let empty_fallback = if matches!(
                crate::schema_::strip_option_ty_(elem_ty),
                Type::Reference(reference) if reference.mutability.is_some()
            ) {
                quote! { ::core::unreachable!("denco derive: 数组借用元素槽未填充") }
            } else {
                quote! { ::core::default::Default::default() }
            };
            quote! {
                #field_index => {
                    let mut __slots = ::core::mem::replace(
                        &mut self.#slot,
                        ::core::array::from_fn(|_| ::core::option::Option::None),
                    );
                    let __array = ::core::array::from_fn(|__i| {
                        match __slots[__i].take() {
                            ::core::option::Option::Some(__value) => __value,
                            ::core::option::Option::None => {
                                #empty_fallback
                            }
                        }
                    });
                    let _ = #len;
                    self.#value_slot = ::core::option::Option::Some(#present);
                    self.state_ = #state_ident::Fields;
                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                }
            }
        })
        .collect()
}

/// 把容器值按字段 presence 包一层：`Option<容器>` 槽是 `Option<Option<容器>>`。
///
/// `container` 是已构造好的容器值表达式；必填字段原样返回，可选字段返回
/// `::core::option::Option::Some(container)`（外层 `Some` 由调用处的
/// `value_slot` 赋值提供）。
fn optional_container_wrap_(
    fields: &[FieldSchema],
    field_index: usize,
    container: TokenStream2,
) -> TokenStream2 {
    let optional = fields
        .get(field_index)
        .is_some_and(|field| field.presence == Presence::Optional);
    if optional {
        quote! { ::core::option::Option::Some(#container) }
    } else {
        container
    }
}

/// 生成 owned 切片容器（Box/Rc/Arc<[T],A>）的解码分支。
#[allow(clippy::type_complexity)]
fn build_owned_arms_(
    owned: &[(
        usize,
        Ident,
        Type,
        AllocatorKind,
        TokenStream2,
        LeafKind,
        Type,
    )],
    fields: &[FieldSchema],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> (
    Vec<TokenStream2>,
    Vec<TokenStream2>,
    Vec<TokenStream2>,
    Vec<TokenStream2>,
) {
    let mut begin_arms = Vec::new();
    let mut bytes_arms = Vec::new();
    let mut value_arms = Vec::new();
    let mut end_arms = Vec::new();
    for (field_index, aux, elem_ty, alloc_kind, kind_tokens, kind, field_ty) in owned {
        let value_slot = format_ident!("__slot_{}_", field_index);
        let alloc_ty = alloc_kind.type_tokens_();
        let alloc_value = alloc_kind.alloc_value_self_();
        if *kind == LeafKind::Bytes {
            let present = optional_container_wrap_(fields, *field_index, quote! { __out });
            let store = if fields
                .get(*field_index)
                .is_some_and(|field| field.presence == Presence::Optional)
            {
                quote! {
                    match value {
                        ::abs_denco::message::ValueRef::Null => {
                            self.#value_slot = ::core::option::Option::Some(
                                ::core::option::Option::None,
                            );
                        }
                        ::abs_denco::message::ValueRef::Bytes(__payload) => {
                            let mut __vec: ::abs_denco::allocator::Vec<#elem_ty, #alloc_ty> =
                                ::abs_denco::allocator::Vec::new_in(#alloc_value);
                            __vec.extend_from_slice(__payload);
                            let __out: #field_ty = __vec.into();
                            self.#value_slot = ::core::option::Option::Some(#present);
                        }
                        _ => {
                            return ::core::result::Result::Err(
                                TrMessageError::WrongType,
                            );
                        }
                    }
                }
            } else {
                quote! {
                    if kind != ::abs_denco::message::TokenKind::Bytes {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                    let __payload = match value {
                        ::abs_denco::message::ValueRef::Bytes(__payload) => __payload,
                        _ => {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                    };
                    let mut __vec: ::abs_denco::allocator::Vec<#elem_ty, #alloc_ty> =
                        ::abs_denco::allocator::Vec::new_in(#alloc_value);
                    __vec.extend_from_slice(__payload);
                    let __out: #field_ty = __vec.into();
                    self.#value_slot = ::core::option::Option::Some(__out);
                }
            };
            bytes_arms.push(quote! {
                #field_index => {
                    #store
                    self.state_ = #state_ident::Fields;
                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                }
            });
            continue;
        }
        begin_arms.push(quote! {
            #field_index => {
                self.state_ = #state_ident::SeqOwned(#field_index);
                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                    elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                    allow_null: false,
                })
            }
        });
        let variant = kind.value_variant();
        let element_value = leaf_value_expr_(*kind, elem_ty, quote! { __payload }, alloc_ctx);
        value_arms.push(quote! {
            #field_index => {
                if kind != #kind_tokens {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
                let __element = match value {
                    #variant(__payload) => #element_value,
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                };
                self.#aux.push(__element);
                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                    elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                    allow_null: false,
                })
            }
        });
        let present = optional_container_wrap_(fields, *field_index, quote! { __out });
        end_arms.push(quote! {
            #field_index => {
                let __vec = ::core::mem::replace(
                    &mut self.#aux,
                    ::abs_denco::allocator::Vec::new_in(#alloc_value),
                );
                let __out: #field_ty = __vec.into();
                self.#value_slot = ::core::option::Option::Some(#present);
                self.state_ = #state_ident::Fields;
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    (begin_arms, bytes_arms, value_arms, end_arms)
}

/// 生成借用切片（`&'a [T]` / `&'a mut [T]`）的序列头分支：重置累积缓冲并请求
/// 首元素。
fn build_borrowed_slice_begin_arms_(
    children: &[BorrowedSliceDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let accum = &child.accum;
            let kind_tokens = child.kind.token_kind();
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_expr = alloc_kind.alloc_value_self_();
            quote! {
                #field_index => {
                    self.#accum = ::abs_denco::allocator::Vec::new_in(#alloc_expr);
                    self.state_ = #state_ident::SeqOwned(#field_index);
                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                        elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                        allow_null: false,
                    })
                }
            }
        })
        .collect()
}

/// 生成 `Option<&'a [T]>` / `Option<&'a mut [T]>` 字段的显式 null 分支。
fn build_borrowed_slice_null_arms_(
    children: &[BorrowedSliceDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .filter(|child| child.optional)
        .map(|child| {
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            quote! {
                #field_index => {
                    self.#slot = ::core::option::Option::Some(::core::option::Option::None);
                    self.state_ = #state_ident::Fields;
                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                }
            }
        })
        .collect()
}

/// 生成借用切片的元素值分支：把元素推进累积缓冲。
fn build_borrowed_slice_value_arms_(
    children: &[BorrowedSliceDec],
    _state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let accum = &child.accum;
            let kind = child.kind;
            let kind_tokens = kind.token_kind();
            let variant = kind.value_variant();
            let element_value =
                leaf_value_expr_(kind, &child.elem_ty, quote! { __payload }, alloc_ctx);
            quote! {
                #field_index => {
                    if kind != #kind_tokens {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                    let __element = match value {
                        #variant(__payload) => #element_value,
                        _ => {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                    };
                    self.#accum.push(__element);
                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                        elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                        allow_null: false,
                    })
                }
            }
        })
        .collect()
}

/// 生成借用切片的收尾分支：累积缓冲 `into_boxed_slice()` 后 `Box::leak`，写入
/// `&'a [T]` / `&'a mut [T]` 槽。
fn build_borrowed_slice_end_arms_(
    children: &[BorrowedSliceDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            let accum = &child.accum;
            let elem_ty = &child.elem_ty;
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_ty = alloc_kind.type_tokens_();
            let alloc_expr = alloc_kind.alloc_value_self_();
            let leaked_expr = if child.mutable {
                quote! { __leaked }
            } else {
                quote! { &*__leaked }
            };
            let wrapped = if child.optional {
                quote! { ::core::option::Option::Some(#leaked_expr) }
            } else {
                leaked_expr
            };
            quote! {
                #field_index => {
                    let __vec = ::core::mem::replace(
                        &mut self.#accum,
                        ::abs_denco::allocator::Vec::new_in(#alloc_expr),
                    );
                    let __boxed: ::abs_denco::allocator::Box<[#elem_ty], #alloc_ty> =
                        __vec.into_boxed_slice();
                    let __leaked = ::abs_denco::allocator::Box::leak(__boxed);
                    self.#slot = ::core::option::Option::Some(#wrapped);
                    self.state_ = #state_ident::Fields;
                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                }
            }
        })
        .collect()
}

/// 生成借用切片（`&'a [Inner]` / `&'a mut [Inner]`）的「请求下一个元素」helper
/// 方法：创建子机并返回元素形态动作。
///
/// 与 `build_vec_elem_helper_` 同形；元素是用户类型（非 Option），元素位置
/// 不接受显式 null，因此 `allow_null` 恒为 `false`。
fn build_borrowed_user_slice_elem_helpers_(
    children: &[BorrowedUserSliceDec],
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let helper_ident = format_ident!("__denco_bu_elem_field_{}", child.field_index);
            let child_slot = &child.child_slot;
            let factory_slot = &child.factory_slot;
            let provider_arg = child_factory_provider_arg_(&child.elem_ty, alloc_ctx);
            quote! {
                fn #helper_ident(
                    &mut self,
                ) -> ::core::result::Result<
                    ::abs_denco::message::DecodeAction,
                    ::abs_denco::message::TrMessageError,
                > {
                    self.#child_slot = ::core::option::Option::Some(
                        (self.#factory_slot)(#provider_arg, &self.config_),
                    );
                    let Some(__child) = self.#child_slot.as_ref() else {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    };
                    let Some(__elem) = __child.start().elem_kind() else {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    };
                    ::core::result::Result::Ok(
                        ::abs_denco::message::DecodeAction::NeedElemOrEnd {
                            elem: __elem,
                            allow_null: false,
                        },
                    )
                }
            }
        })
        .collect()
}

/// 生成借用切片的序列头分支：重置累积缓冲并请求首元素。
fn build_borrowed_user_slice_begin_arms_(
    children: &[BorrowedUserSliceDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let accum = &child.accum;
            let helper_ident = format_ident!("__denco_bu_elem_field_{}", field_index);
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_expr = alloc_kind.alloc_value_self_();
            quote! {
                #field_index => {
                    self.#accum = ::abs_denco::allocator::Vec::new_in(#alloc_expr);
                    let __action = self.#helper_ident()?;
                    self.state_ = #state_ident::SeqUserAwaitNext(#field_index);
                    ::core::result::Result::Ok(__action)
                }
            }
        })
        .collect()
}

/// 生成 `Option<&'a [Inner]>` / `Option<&'a mut [Inner]>` 字段的显式 null 分支。
fn build_borrowed_user_slice_null_arms_(
    children: &[BorrowedUserSliceDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .filter(|child| child.optional)
        .map(|child| {
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            quote! {
                #field_index => {
                    self.#slot = ::core::option::Option::Some(::core::option::Option::None);
                    self.state_ = #state_ident::Fields;
                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                }
            }
        })
        .collect()
}

/// 生成借用切片的元素事件分支：路由子机，Done 后 push 累积缓冲并重建子机。
fn build_borrowed_user_slice_user_arms_(
    children: &[BorrowedUserSliceDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let accum = &child.accum;
            let child_slot = &child.child_slot;
            let helper_ident = format_ident!("__denco_bu_elem_field_{}", field_index);
            quote! {
                #field_index => {
                    let __action = match self.#child_slot.as_mut() {
                        ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    if matches!(__action, DecodeAction::Done) {
                        let Some(__child) = self.#child_slot.take() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        let __output = match __child.finish() {
                            ::core::result::Result::Ok(__output) => __output,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                        self.#accum.push(__output);
                        let __action = self.#helper_ident()?;
                        self.state_ = #state_ident::SeqUserAwaitNext(#field_index);
                        return ::core::result::Result::Ok(__action);
                    }
                    ::core::result::Result::Ok(__action)
                }
            }
        })
        .collect()
}

/// 生成借用切片的 `SeqUserAwaitNext` 分支：`SeqEnd` 时把累积缓冲
/// `into_boxed_slice() → Box::leak` 写入 `&'a [Inner]` / `&'a mut [Inner]` 槽；
/// 其它事件路由给子机并回到 `SeqUser`。
fn build_borrowed_user_slice_next_arms_(
    children: &[BorrowedUserSliceDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            let accum = &child.accum;
            let child_slot = &child.child_slot;
            let elem_ty = &child.elem_ty;
            let alloc_kind = alloc_ctx
                .borrowed_allocator_kind_()
                .expect("含借用字段的类型必须恰好 1 个 allocator 参数");
            let alloc_ty = alloc_kind.type_tokens_();
            let alloc_expr = alloc_kind.alloc_value_self_();
            let leaked_expr = if child.mutable {
                quote! { __leaked }
            } else {
                quote! { &*__leaked }
            };
            let wrapped = if child.optional {
                quote! { ::core::option::Option::Some(#leaked_expr) }
            } else {
                leaked_expr
            };
            quote! {
                #field_index => {
                    if matches!(__event, TokenEvent::SeqEnd) {
                        let _ = self.#child_slot.take();
                        let __vec = ::core::mem::replace(
                            &mut self.#accum,
                            ::abs_denco::allocator::Vec::new_in(#alloc_expr),
                        );
                        let __boxed: ::abs_denco::allocator::Box<[#elem_ty], #alloc_ty> =
                            __vec.into_boxed_slice();
                        let __leaked = ::abs_denco::allocator::Box::leak(__boxed);
                        self.#slot = ::core::option::Option::Some(#wrapped);
                        self.state_ = #state_ident::Fields;
                        return ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd);
                    }
                    let __action = match self.#child_slot.as_mut() {
                        ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    self.state_ = #state_ident::SeqUser(#field_index);
                    ::core::result::Result::Ok(__action)
                }
            }
        })
        .collect()
}

/// `[Inner; N]` 的序列头分支：校验 count、初始化槽并创建首个子机。
fn build_array_user_begin_arms_(
    children: &[(usize, Ident, Type, usize)],
    child_slots: &[Ident],
    factory_slots: &[Ident],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .enumerate()
        .map(|(ordinal, (field_index, slot, elem_ty, len))| {
            let child_slot = &child_slots[ordinal];
            let factory_slot = &factory_slots[ordinal];
            let provider_arg = child_factory_provider_arg_(elem_ty, alloc_ctx);
            quote! {
                #field_index => {
                    if let ::core::option::Option::Some(__count) = count
                        && __count != #len
                    {
                        return ::core::result::Result::Err(TrMessageError::CountMismatch);
                    }
                    self.#slot =
                        ::core::array::from_fn(|_| ::core::option::Option::None);
                    if #len == 0usize {
                        self.state_ = #state_ident::ArrayUserEnd(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedSeqEnd,
                        );
                    }
                    self.#child_slot = ::core::option::Option::Some(
                        (self.#factory_slot)(#provider_arg, &self.config_),
                    );
                    let Some(__child) = self.#child_slot.as_ref() else {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    };
                    let __action = __child.start();
                    self.state_ =
                        #state_ident::ArrayUserValue(#field_index, 0usize);
                    ::core::result::Result::Ok(__action)
                }
            }
        })
        .collect()
}

/// `[Inner; N]` 的元素事件：路由子机、Done 后落槽并创建下一个子机。
fn build_array_user_value_arms_(
    children: &[(usize, Ident, Type, usize)],
    child_slots: &[Ident],
    factory_slots: &[Ident],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .enumerate()
        .map(|(ordinal, (field_index, slot, elem_ty, len))| {
            let child_slot = &child_slots[ordinal];
            let factory_slot = &factory_slots[ordinal];
            let provider_arg = child_factory_provider_arg_(elem_ty, alloc_ctx);
            quote! {
                #field_index => {
                    let __action = match self.#child_slot.as_mut() {
                        ::core::option::Option::Some(__child) => {
                            __child.on_event(__event)?
                        }
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    if matches!(__action, DecodeAction::Done) {
                        let Some(__child) = self.#child_slot.take() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        let __output = match __child.finish() {
                            ::core::result::Result::Ok(__output) => __output,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                        match self.#slot.get_mut(__offset) {
                            ::core::option::Option::Some(__target) => {
                                *__target = ::core::option::Option::Some(__output);
                            }
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                        let __next = __offset + 1usize;
                        if __next < #len {
                            self.#child_slot = ::core::option::Option::Some(
                                (self.#factory_slot)(#provider_arg, &self.config_),
                            );
                            let Some(__child) = self.#child_slot.as_ref() else {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            };
                            let __action = __child.start();
                            self.state_ = #state_ident::ArrayUserValue(
                                #field_index,
                                __next,
                            );
                            return ::core::result::Result::Ok(__action);
                        }
                        self.state_ = #state_ident::ArrayUserEnd(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedSeqEnd,
                        );
                    }
                    ::core::result::Result::Ok(__action)
                }
            }
        })
        .collect()
}

/// 数组位置的显式 null 分支（`Option<[T; N]>` 的 None）。
fn build_array_null_arms_(fields: &[FieldSchema], state_ident: &Ident) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence != Presence::Optional
            || !matches!(
                field.wire,
                WireShape::ArrayLeaf { .. }
                    | WireShape::ArrayUser { .. }
                    | WireShape::ArrayBorrowedLeaf { .. }
            )
        {
            continue;
        }
        let field_index = field.index;
        let value_slot = format_ident!("__slot_{}_", field_index);
        arms.push(quote! {
            #field_index => {
                self.#value_slot =
                    ::core::option::Option::Some(::core::option::Option::None);
                self.state_ = #state_ident::Fields;
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    arms
}

/// `[Inner; N]` 的序列尾分支：装配数组并回到字段循环。
fn build_array_user_end_arms_(
    children: &[(usize, Ident, Type, usize)],
    fields: &[FieldSchema],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|(field_index, slot, elem_ty, len)| {
            let value_slot = format_ident!("__slot_{}_", field_index);
            let present = optional_container_wrap_(fields, *field_index, quote! { __array });
            quote! {
                #field_index => {
                    let mut __slots = ::core::mem::replace(
                        &mut self.#slot,
                        ::core::array::from_fn(|_| ::core::option::Option::None),
                    );
                    let mut __vec: ::abs_denco::allocator::Vec<#elem_ty> =
                        ::abs_denco::allocator::Vec::new();
                    for __item in __slots.iter_mut() {
                        match __item.take() {
                            ::core::option::Option::Some(__value) => __vec.push(__value),
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                    }
                    let __array: [#elem_ty; #len] =
                        match ::core::convert::TryInto::<[#elem_ty; #len]>::try_into(__vec) {
                            ::core::result::Result::Ok(__array) => __array,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                    self.#value_slot = ::core::option::Option::Some(#present);
                    self.state_ = #state_ident::Fields;
                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                }
            }
        })
        .collect()
}

/// owned 切片容器 + 用户类型元素的序列头分支：重置累积缓冲并创建首个子机。
fn build_owned_user_begin_arms_(
    children: &[(usize, Ident, Type, AllocatorKind, Type, Type)],
    child_slots: &[Ident],
    factory_slots: &[Ident],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .enumerate()
        .map(
            |(ordinal, (field_index, accum, _elem_ty, alloc_kind, _field_ty, user_ty))| {
                let alloc_value = alloc_kind.alloc_value_self_();
                let child_slot = &child_slots[ordinal];
                let factory_slot = &factory_slots[ordinal];
                let provider_arg = child_factory_provider_arg_(user_ty, alloc_ctx);
                quote! {
                    #field_index => {
                        self.#accum =
                            ::abs_denco::allocator::Vec::new_in(#alloc_value);
                        self.#child_slot = ::core::option::Option::Some(
                            (self.#factory_slot)(#provider_arg, &self.config_),
                        );
                        let Some(__child) = self.#child_slot.as_ref() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        let Some(__elem) = __child.start().elem_kind() else {
                            return ::core::result::Result::Err(
                                ::abs_denco::message::TrMessageError::UnexpectedToken,
                            );
                        };
                        self.state_ = #state_ident::SeqUserAwaitNext(#field_index);
                        ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: __elem,
                                allow_null: false,
                            },
                        )
                    }
                }
            },
        )
        .collect()
}

/// owned 切片容器 + 用户类型元素的 `SeqUser`（子机已激活）事件分支。
fn build_owned_user_event_arms_(
    children: &[(usize, Ident, Type, AllocatorKind, Type, Type)],
    child_slots: &[Ident],
    factory_slots: &[Ident],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .enumerate()
        .map(
            |(ordinal, (field_index, accum, _elem_ty, _alloc_tokens, _field_ty, user_ty))| {
                let child_slot = &child_slots[ordinal];
                let factory_slot = &factory_slots[ordinal];
                let provider_arg = child_factory_provider_arg_(user_ty, alloc_ctx);
                quote! {
                    #field_index => {
                        let __action = match self.#child_slot.as_mut() {
                            ::core::option::Option::Some(__child) => {
                                __child.on_event(__event)?
                            }
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                        if matches!(__action, DecodeAction::Done) {
                            let Some(__child) = self.#child_slot.take() else {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            };
                            let __output = match __child.finish() {
                                ::core::result::Result::Ok(__output) => __output,
                                ::core::result::Result::Err(_) => {
                                    return ::core::result::Result::Err(
                                        TrMessageError::UnexpectedToken,
                                    );
                                }
                            };
                            self.#accum.push(__output);
                            self.#child_slot = ::core::option::Option::Some(
                                (self.#factory_slot)(#provider_arg, &self.config_),
                            );
                            let Some(__child) = self.#child_slot.as_ref() else {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            };
                            let Some(__elem) = __child.start().elem_kind() else {
                                return ::core::result::Result::Err(
                                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                                );
                            };
                            self.state_ =
                                #state_ident::SeqUserAwaitNext(#field_index);
                            return ::core::result::Result::Ok(
                                DecodeAction::NeedElemOrEnd {
                                    elem: __elem,
                                    allow_null: false,
                                },
                            );
                        }
                        ::core::result::Result::Ok(__action)
                    }
                }
            },
        )
        .collect()
}

/// owned 切片容器 + 用户类型元素的 `SeqUserAwaitNext` 事件分支：外层 `SeqEnd`
/// 时把累积缓冲转入容器。
fn build_owned_user_next_arms_(
    children: &[(usize, Ident, Type, AllocatorKind, Type, Type)],
    child_slots: &[Ident],
    fields: &[FieldSchema],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .enumerate()
        .map(
            |(ordinal, (field_index, accum, _elem_ty, alloc_kind, field_ty, _user_ty))| {
                let alloc_value = alloc_kind.alloc_value_self_();
                let child_slot = &child_slots[ordinal];
                let value_slot = format_ident!("__slot_{}_", field_index);
                let present = optional_container_wrap_(fields, *field_index, quote! { __out });
                quote! {
                    #field_index => {
                        if matches!(__event, TokenEvent::SeqEnd) {
                            let _ = self.#child_slot.take();
                            let __vec = ::core::mem::replace(
                                &mut self.#accum,
                                ::abs_denco::allocator::Vec::new_in(#alloc_value),
                            );
                            let __out: #field_ty = __vec.into();
                            self.#value_slot = ::core::option::Option::Some(#present);
                            self.state_ = #state_ident::Fields;
                            return ::core::result::Result::Ok(
                                DecodeAction::NeedFieldOrEnd,
                            );
                        }
                        if matches!(__event, TokenEvent::Null) {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                        let __action = match self.#child_slot.as_mut() {
                            ::core::option::Option::Some(__child) => {
                                __child.on_event(__event)?
                            }
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                        self.state_ = #state_ident::SeqUser(#field_index);
                        ::core::result::Result::Ok(__action)
                    }
                }
            },
        )
        .collect()
}

/// 自由 map 的 `MapBegin` 事件分支：构造空 map 并请求第一个 entry。
fn build_map_begin_event_arms_(
    fields: &[FieldSchema],
    slot_idents: &[Ident],
    map_children: &[StructMapChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let (container, key) = match field.wire {
            WireShape::MapLeaf { container, key, .. }
            | WireShape::MapUser { container, key }
            | WireShape::MapNestedSeq { container, key, .. } => (container, key),
            _ => continue,
        };
        let _ = map_children;
        let field_index = field.index;
        let slot = &slot_idents[field_index];
        let new_expr = container.new_expr_();
        let key_tokens = key.token_kind();
        arms.push(quote! {
            #field_index => {
                self.#slot = ::core::option::Option::Some(#new_expr);
                self.state_ = #state_ident::MapKey(#field_index);
                ::core::result::Result::Ok(DecodeAction::NeedEntryOrEnd {
                    key: #key_tokens,
                })
            }
        });
    }
    arms
}

/// 字段是否为「可选自由 map」：可选 map 的槽直接存内层 map，而不是
/// `Option<map>`，这样解析期间 `self.#slot.as_mut()` 的既有代码无需区分
/// `Some(Some(map))`。
fn optional_map_slot_(field: &FieldSchema) -> bool {
    field.presence == Presence::Optional
        && matches!(
            field.wire,
            WireShape::MapLeaf { .. } | WireShape::MapUser { .. } | WireShape::MapNestedSeq { .. }
        )
}

/// 自由 map 位置的显式 null 分支（`Option<map>` 的 None）。
fn build_map_null_arms_(fields: &[FieldSchema], state_ident: &Ident) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if !optional_map_slot_(field) {
            continue;
        }
        let field_index = field.index;
        let slot = format_ident!("__slot_{}_", field_index);
        arms.push(quote! {
            #field_index => {
                self.#slot = ::core::option::Option::None;
                self.state_ = #state_ident::Fields;
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    arms
}

/// 自由 map 的 key 事件分支：落 key 槽并请求 value 的动作。
fn build_map_key_arms_(
    fields: &[FieldSchema],
    map_children: &[StructMapChildDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let key_slot = format_ident!("__map_key_{}_", field_index);
        match field.wire {
            WireShape::MapLeaf {
                key,
                value: value_kind,
                ..
            } => {
                let key_tokens = key.token_kind();
                let value_tokens = value_kind.token_kind();
                let key_store = build_leaf_store_(
                    key,
                    &key_slot,
                    false,
                    &AllocatorKind::None,
                    &crate::schema_::map_key_ty_(&field.ty),
                    alloc_ctx,
                );
                arms.push(quote! {
                    #field_index => {
                        if kind != #key_tokens {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                        #key_store
                        self.state_ = #state_ident::MapLeafValue(#field_index);
                        ::core::result::Result::Ok(DecodeAction::NeedValue {
                            kind: #value_tokens,
                        })
                    }
                });
            }
            WireShape::MapUser { key, .. } => {
                let key_tokens = key.token_kind();
                let key_store = build_leaf_store_(
                    key,
                    &key_slot,
                    false,
                    &AllocatorKind::None,
                    &crate::schema_::map_key_ty_(&field.ty),
                    alloc_ctx,
                );
                let Some(child) = map_children
                    .iter()
                    .find(|child| child.field_index == field_index)
                else {
                    continue;
                };
                let child_slot = &child.child_slot;
                let factory_slot = &child.factory_slot;
                let provider_arg = child_factory_provider_arg_(&child.user_ty, alloc_ctx);
                arms.push(quote! {
                    #field_index => {
                        if kind != #key_tokens {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                        #key_store
                        self.#child_slot = ::core::option::Option::Some(
                            (self.#factory_slot)(#provider_arg, &self.config_),
                        );
                        let Some(__child) = self.#child_slot.as_ref() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        let __action = __child.start();
                        self.state_ = #state_ident::MapChild(#field_index);
                        ::core::result::Result::Ok(__action)
                    }
                });
            }
            WireShape::MapNestedSeq { key, .. } => {
                let key_tokens = key.token_kind();
                let key_store = build_leaf_store_(
                    key,
                    &key_slot,
                    false,
                    &AllocatorKind::None,
                    &crate::schema_::map_key_ty_(&field.ty),
                    alloc_ctx,
                );
                arms.push(quote! {
                    #field_index => {
                        if kind != #key_tokens {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                        #key_store
                        self.state_ = #state_ident::MapNestedBegin(#field_index);
                        ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                    }
                });
            }
            _ => continue,
        }
    }
    arms
}

/// 自由 map 的 leaf value 事件分支：插入 entry 并回到 entry 位置。
fn build_map_leaf_value_arms_(
    fields: &[FieldSchema],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let WireShape::MapLeaf {
            container,
            key,
            value: value_kind,
        } = field.wire
        else {
            continue;
        };
        let field_index = field.index;
        let slot = format_ident!("__slot_{}_", field_index);
        let key_slot = format_ident!("__map_key_{}_", field_index);
        let key_tokens = key.token_kind();
        let value_tokens = value_kind.token_kind();
        let insert = container.insert_stmt_(quote! { __map }, quote! { __key }, quote! { __value });
        let value_expr = leaf_value_expr_(
            value_kind,
            &crate::schema_::map_value_ty_(&field.ty),
            quote! { __payload },
            alloc_ctx,
        );
        let conversion = if value_kind == LeafKind::Unit {
            quote! {
                match value {
                    ::abs_denco::message::ValueRef::Null => (),
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                }
            }
        } else {
            let variant = value_kind.value_variant();
            quote! {
                match value {
                    #variant(__payload) => #value_expr,
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                }
            }
        };
        arms.push(quote! {
            #field_index => {
                if kind != #value_tokens {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
                let __value = #conversion;
                let __key = match self.#key_slot.take() {
                    ::core::option::Option::Some(__key) => __key,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                match self.#slot.as_mut() {
                    ::core::option::Option::Some(__map) => {
                        #insert
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                }
                self.state_ = #state_ident::MapKey(#field_index);
                ::core::result::Result::Ok(DecodeAction::NeedEntryOrEnd {
                    key: #key_tokens,
                })
            }
        });
    }
    arms
}

/// 自由 map 的用户类型 value 事件分支：路由子机，Done 后插入 entry。
fn build_map_child_arms_(
    fields: &[FieldSchema],
    map_children: &[StructMapChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let WireShape::MapUser { container, key } = field.wire else {
            continue;
        };
        let Some(child) = map_children
            .iter()
            .find(|child| child.field_index == field.index)
        else {
            continue;
        };
        let field_index = field.index;
        let slot = format_ident!("__slot_{}_", field_index);
        let key_slot = format_ident!("__map_key_{}_", field_index);
        let child_slot = &child.child_slot;
        let key_tokens = key.token_kind();
        let insert =
            container.insert_stmt_(quote! { __map }, quote! { __key }, quote! { __output });
        arms.push(quote! {
            #field_index => {
                let __action = match self.#child_slot.as_mut() {
                    ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                if matches!(__action, DecodeAction::Done) {
                    let Some(__child) = self.#child_slot.take() else {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    };
                    let __output = match __child.finish() {
                        ::core::result::Result::Ok(__output) => __output,
                        ::core::result::Result::Err(_) => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    let __key = match self.#key_slot.take() {
                        ::core::option::Option::Some(__key) => __key,
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    match self.#slot.as_mut() {
                        ::core::option::Option::Some(__map) => {
                            #insert
                        }
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    }
                    self.state_ = #state_ident::MapKey(#field_index);
                    return ::core::result::Result::Ok(DecodeAction::NeedEntryOrEnd {
                        key: #key_tokens,
                    });
                }
                ::core::result::Result::Ok(__action)
            }
        });
    }
    arms
}

/// 自由 map 的 `MapEnd` 事件分支：回到字段循环。
fn build_map_end_arms_(fields: &[FieldSchema], state_ident: &Ident) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped
            || !matches!(
                field.wire,
                WireShape::MapLeaf { .. }
                    | WireShape::MapUser { .. }
                    | WireShape::MapNestedSeq { .. }
            )
        {
            continue;
        }
        let field_index = field.index;
        arms.push(quote! {
            #field_index => {
                self.state_ = #state_ident::Fields;
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    arms
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// `Vec<map>` / `Vec<Option<map>>` 字段（map 作为序列元素）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成 `Vec<map>` 字段的序列头分支：分配外层容器并请求首个 map 元素。
fn build_vec_map_seq_begin_arms_(
    vec_map_children: &[StructVecMapChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    vec_map_children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            let new_expr = child.container.new_expr_(&child.allocator);
            let alloc = if child.field_optional {
                quote! {
                    self.#slot = ::core::option::Option::Some(
                        ::core::option::Option::Some(#new_expr),
                    );
                }
            } else {
                quote! {
                    self.#slot = ::core::option::Option::Some(#new_expr);
                }
            };
            let elem_optional = child.elem_optional;
            quote! {
                #field_index => {
                    #alloc
                    self.state_ = #state_ident::SeqMapElem(#field_index);
                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                        elem: ::abs_denco::message::ElemKind::Map,
                        allow_null: #elem_optional,
                    })
                }
            }
        })
        .collect()
}

/// 生成 `Option<Vec<map>>` 字段的显式 null 分支。
fn build_vec_map_seq_null_arms_(
    vec_map_children: &[StructVecMapChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_map_children {
        if !child.field_optional {
            continue;
        }
        let field_index = child.field_index;
        let slot = format_ident!("__slot_{}_", field_index);
        arms.push(quote! {
            #field_index => {
                self.#slot = ::core::option::Option::Some(::core::option::Option::None);
                self.state_ = #state_ident::Fields;
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
            }
        });
    }
    arms
}

/// 生成 `SeqMapElem` 状态分支：收到 map 头进入 entry 循环，显式 null 写 None
/// 元素，`SeqEnd` 回到字段循环。
fn build_vec_map_elem_arms_(
    vec_map_children: &[StructVecMapChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    vec_map_children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            let map_slot = &child.map_slot;
            let map_new_expr = child.map.new_expr_();
            let key_tokens = child.key.token_kind();
            let elem_optional = child.elem_optional;
            let push_pattern = if child.field_optional {
                quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
            } else {
                quote! { ::core::option::Option::Some(__vec) }
            };
            // 元素位置的显式 null 分支只在 `Vec<Option<map>>` 时生成，避免对
            // `Vec<map>` 生成 `push(None)` 的类型错误代码。
            let null_arm = if elem_optional {
                let push_none = child
                    .container
                    .push_stmt_(quote! { __vec }, quote! { ::core::option::Option::None });
                quote! {
                    if matches!(__event, TokenEvent::Null) {
                        match self.#slot.as_mut() {
                            #push_pattern => {
                                #push_none
                            }
                            _ => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                        return ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                            elem: ::abs_denco::message::ElemKind::Map,
                            allow_null: true,
                        });
                    }
                }
            } else {
                quote! {}
            };
            quote! {
                #field_index => {
                    if matches!(__event, TokenEvent::MapBegin { .. }) {
                        self.#map_slot = ::core::option::Option::Some(#map_new_expr);
                        self.state_ = #state_ident::SeqMapKey(#field_index);
                        return ::core::result::Result::Ok(DecodeAction::NeedEntryOrEnd {
                            key: #key_tokens,
                        });
                    }
                    #null_arm
                    if matches!(__event, TokenEvent::SeqEnd) {
                        self.state_ = #state_ident::Fields;
                        return ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd);
                    }
                    ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                }
            }
        })
        .collect()
}

/// 生成 `SeqMapKey` 状态的 key 事件分支（leaf value 请求值，用户类型 value
/// 创建子机）。
fn build_vec_map_key_arms_(
    vec_map_children: &[StructVecMapChildDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_map_children {
        let field_index = child.field_index;
        let key_slot = &child.key_slot;
        let key_tokens = child.key.token_kind();
        let key_store = build_leaf_store_(
            child.key,
            key_slot,
            false,
            &AllocatorKind::None,
            &crate::schema_::map_key_ty_(&child.elem_map_ty),
            alloc_ctx,
        );
        match child.value {
            crate::schema_::MapElemValue::Leaf(value_kind) => {
                let value_tokens = value_kind.token_kind();
                arms.push(quote! {
                    #field_index => {
                        if kind != #key_tokens {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                        #key_store
                        self.state_ = #state_ident::SeqMapLeafValue(#field_index);
                        ::core::result::Result::Ok(DecodeAction::NeedValue {
                            kind: #value_tokens,
                        })
                    }
                });
            }
            crate::schema_::MapElemValue::User => {
                let Some(user) = &child.user else {
                    continue;
                };
                let child_slot = &user.child_slot;
                let factory_slot = &user.factory_slot;
                let provider_arg = child_factory_provider_arg_(&user.user_ty, alloc_ctx);
                arms.push(quote! {
                    #field_index => {
                        if kind != #key_tokens {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                        #key_store
                        self.#child_slot = ::core::option::Option::Some(
                            (self.#factory_slot)(#provider_arg, &self.config_),
                        );
                        let Some(__child) = self.#child_slot.as_ref() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        let __action = __child.start();
                        self.state_ = #state_ident::SeqMapChild(#field_index);
                        ::core::result::Result::Ok(__action)
                    }
                });
            }
        }
    }
    arms
}

/// 生成 `SeqMapLeafValue` 状态的 leaf value 事件分支（插入 entry 并请求下一个）。
fn build_vec_map_leaf_value_arms_(
    vec_map_children: &[StructVecMapChildDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_map_children {
        let crate::schema_::MapElemValue::Leaf(value_kind) = child.value else {
            continue;
        };
        let field_index = child.field_index;
        let map_slot = &child.map_slot;
        let key_slot = &child.key_slot;
        let key_tokens = child.key.token_kind();
        let value_tokens = value_kind.token_kind();
        let insert = child
            .map
            .insert_stmt_(quote! { __map }, quote! { __key }, quote! { __value });
        let value_expr = leaf_value_expr_(
            value_kind,
            &crate::schema_::map_value_ty_(&child.elem_map_ty),
            quote! { __payload },
            alloc_ctx,
        );
        let conversion = if value_kind == LeafKind::Unit {
            quote! {
                match value {
                    ::abs_denco::message::ValueRef::Null => (),
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                }
            }
        } else {
            let variant = value_kind.value_variant();
            quote! {
                match value {
                    #variant(__payload) => #value_expr,
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                }
            }
        };
        arms.push(quote! {
            #field_index => {
                if kind != #value_tokens {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
                let __value = #conversion;
                let __key = match self.#key_slot.take() {
                    ::core::option::Option::Some(__key) => __key,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                match self.#map_slot.as_mut() {
                    ::core::option::Option::Some(__map) => {
                        #insert
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                }
                self.state_ = #state_ident::SeqMapKey(#field_index);
                ::core::result::Result::Ok(DecodeAction::NeedEntryOrEnd {
                    key: #key_tokens,
                })
            }
        });
    }
    arms
}

/// 生成 `SeqMapKey` 状态的 `MapEnd` 分支：把当前 map push 进外层容器并请求
/// 下一个元素。
fn build_vec_map_end_arms_(
    vec_map_children: &[StructVecMapChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    vec_map_children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            let map_slot = &child.map_slot;
            let elem_optional = child.elem_optional;
            let push_pattern = if child.field_optional {
                quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
            } else {
                quote! { ::core::option::Option::Some(__vec) }
            };
            let push_map = if elem_optional {
                child.container.push_stmt_(
                    quote! { __vec },
                    quote! { ::core::option::Option::Some(__map) },
                )
            } else {
                child
                    .container
                    .push_stmt_(quote! { __vec }, quote! { __map })
            };
            quote! {
                #field_index => {
                    let __map = match self.#map_slot.take() {
                        ::core::option::Option::Some(__map) => __map,
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    match self.#slot.as_mut() {
                        #push_pattern => {
                            #push_map
                        }
                        _ => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    }
                    self.state_ = #state_ident::SeqMapElem(#field_index);
                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                        elem: ::abs_denco::message::ElemKind::Map,
                        allow_null: #elem_optional,
                    })
                }
            }
        })
        .collect()
}

/// 生成 `SeqMapChild` 状态分支：路由用户类型 value 子机，Done 后插入 entry。
fn build_vec_map_child_arms_(
    vec_map_children: &[StructVecMapChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_map_children {
        let Some(user) = &child.user else {
            continue;
        };
        let field_index = child.field_index;
        let map_slot = &child.map_slot;
        let key_slot = &child.key_slot;
        let child_slot = &user.child_slot;
        let key_tokens = child.key.token_kind();
        let insert =
            child
                .map
                .insert_stmt_(quote! { __map }, quote! { __key }, quote! { __output });
        arms.push(quote! {
            #field_index => {
                let __action = match self.#child_slot.as_mut() {
                    ::core::option::Option::Some(__child) => __child.on_event(__event)?,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                if matches!(__action, DecodeAction::Done) {
                    let Some(__child) = self.#child_slot.take() else {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    };
                    let __output = match __child.finish() {
                        ::core::result::Result::Ok(__output) => __output,
                        ::core::result::Result::Err(_) => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    let __key = match self.#key_slot.take() {
                        ::core::option::Option::Some(__key) => __key,
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    match self.#map_slot.as_mut() {
                        ::core::option::Option::Some(__map) => {
                            #insert
                        }
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    }
                    self.state_ = #state_ident::SeqMapKey(#field_index);
                    return ::core::result::Result::Ok(DecodeAction::NeedEntryOrEnd {
                        key: #key_tokens,
                    });
                }
                ::core::result::Result::Ok(__action)
            }
        });
    }
    arms
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 嵌套内联序列与 map 内联序列
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成内层用户类型元素「请求下一个元素」的 helper 方法。
///
/// `prefix` 区分嵌套序列字段（`nested`）与 map 内联序列字段（`map_nested`），
/// 避免同一 struct 内两种字段的 helper 名冲突。helper 惰性创建下一个子机并按其
/// `start()` 形状返回 `ElemKind`，与 `Vec<用户类型>` 的元素请求完全同构。
fn build_nested_elem_helper_(
    field_index: usize,
    user: &StructNestedUserDec,
    inner_elem_optional: bool,
    prefix: &str,
    alloc_ctx: &AllocContext,
) -> TokenStream2 {
    let helper_ident = format_ident!("__denco_{}_elem_field_{}", prefix, field_index);
    let slot = &user.slot;
    let factory_slot = &user.factory_slot;
    let active_slot = &user.active_slot;
    let provider_arg = child_factory_provider_arg_(&user.user_ty, alloc_ctx);
    quote! {
        fn #helper_ident(
            &mut self,
        ) -> ::core::result::Result<
            ::abs_denco::message::DecodeAction,
            ::abs_denco::message::TrMessageError,
        > {
            // 标记子机尚未收到事件：`SeqEnd` 只有在子机已开始时才属于子机自身。
            self.#active_slot = false;
            self.#slot =
                ::core::option::Option::Some((self.#factory_slot)(#provider_arg, &self.config_));
            let Some(__child) = self.#slot.as_ref() else {
                return ::core::result::Result::Err(
                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                );
            };
            let Some(__elem) = __child.start().elem_kind() else {
                return ::core::result::Result::Err(
                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                );
            };
            ::core::result::Result::Ok(
                ::abs_denco::message::DecodeAction::NeedElemOrEnd {
                    elem: __elem,
                    allow_null: #inner_elem_optional,
                },
            )
        }
    }
}

/// 生成嵌套内联序列字段的「外层序列头」分支：构造外层容器并请求首个内层序列。
///
/// 该分支并入 `SeqBegin` / `SeqBeginOrNull` 状态组：字段位置是 `Option<...>` 时
/// 槽写成 `Some(Some(outer))`，否则 `Some(outer)`。
fn build_nested_seq_begin_arms_(
    children: &[StructNestedChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            let new_expr = child.container.new_expr_(&child.allocator);
            let alloc = if child.field_optional {
                quote! {
                    self.#slot = ::core::option::Option::Some(
                        ::core::option::Option::Some(#new_expr),
                    );
                }
            } else {
                quote! { self.#slot = ::core::option::Option::Some(#new_expr); }
            };
            let allow_null = child.elem_optional;
            quote! {
                #field_index => {
                    #alloc
                    self.state_ = #state_ident::NestedOuterElem(#field_index);
                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                        elem: ::abs_denco::message::ElemKind::Seq,
                        allow_null: #allow_null,
                    })
                }
            }
        })
        .collect()
}

/// 生成 `Option<Vec<Vec<T>>>` 字段的显式 null 分支（字段位置 None）。
fn build_nested_seq_null_arms_(
    children: &[StructNestedChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .filter(|child| child.field_optional)
        .map(|child| {
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            quote! {
                #field_index => {
                    self.#slot = ::core::option::Option::Some(::core::option::Option::None);
                    self.state_ = #state_ident::Fields;
                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                }
            }
        })
        .collect()
}

/// 生成嵌套内联序列外层元素位的分支（外层元素 / 内层序列头 / 外层结束）。
///
/// 外层元素位由 `ElemKind::Seq` 驱动：token 层读内层数组头并发 `SeqBegin`，
/// `allow_null` 时发 `TokenEvent::Null`；外层结束发 `SeqEnd`。
fn build_nested_outer_arms_(
    children: &[StructNestedChildDec],
    state_ident: &Ident,
    slot_idents: &[Ident],
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let slot = &slot_idents[field_index];
            let accum = format_ident!("__nested_inner_{}_", field_index);
            let elem_optional = child.elem_optional;
            let slot_pattern = if child.field_optional {
                quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
            } else {
                quote! { ::core::option::Option::Some(__vec) }
            };
            let push_none = child
                .container
                .push_stmt_(quote! { __vec }, quote! { ::core::option::Option::None });
            let null_arm = if elem_optional {
                quote! {
                    match self.#slot.as_mut() {
                        #slot_pattern => {
                            #push_none
                        }
                        _ => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    }
                    return ::core::result::Result::Ok(
                        DecodeAction::NeedElemOrEnd {
                            elem: ::abs_denco::message::ElemKind::Seq,
                            allow_null: true,
                        },
                    );
                }
            } else {
                quote! {
                    return ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    );
                }
            };
            let inner_new_expr = child.inner_container.new_expr_(&child.inner_allocator);
            let inner_elem_optional = child.inner_elem_optional;
            let inner_begin = match child.inner {
                crate::schema_::NestedInnerElem::Leaf(kind) => {
                    let kind_tokens = kind.token_kind();
                    quote! {
                        self.state_ = #state_ident::NestedInnerElem(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                allow_null: #inner_elem_optional,
                            },
                        );
                    }
                }
                crate::schema_::NestedInnerElem::User => {
                    let user = child.user.as_ref().expect("用户类型内层必须有子机槽");
                    let user_slot = &user.slot;
                    let factory_slot = &user.factory_slot;
                    let active_slot = &user.active_slot;
                    let provider_arg = child_factory_provider_arg_(&user.user_ty, alloc_ctx);
                    quote! {
                        self.#user_slot = ::core::option::Option::Some(
                            (self.#factory_slot)(#provider_arg, &self.config_),
                        );
                        let Some(__child) = self.#user_slot.as_ref() else {
                            return ::core::result::Result::Err(
                                ::abs_denco::message::TrMessageError::UnexpectedToken,
                            );
                        };
                        let Some(__elem) = __child.start().elem_kind() else {
                            return ::core::result::Result::Err(
                                ::abs_denco::message::TrMessageError::UnexpectedToken,
                            );
                        };
                        self.#active_slot = false;
                        self.state_ = #state_ident::NestedInnerUser(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: __elem,
                                allow_null: #inner_elem_optional,
                            },
                        );
                    }
                }
            };
            quote! {
                #field_index => {
                    if matches!(__event, TokenEvent::SeqEnd) {
                        match self.#slot.as_ref() {
                            ::core::option::Option::Some(_) => {
                                self.state_ = #state_ident::Fields;
                                return ::core::result::Result::Ok(
                                    DecodeAction::NeedFieldOrEnd,
                                );
                            }
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                    }
                    if matches!(__event, TokenEvent::Null) {
                        #null_arm
                    }
                    if matches!(__event, TokenEvent::SeqBegin { .. }) {
                        self.#accum = #inner_new_expr;
                        #inner_begin
                    }
                    ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                }
            }
        })
        .collect()
}

/// 生成内层 leaf 元素位的分支（元素值 / 内层序列结束）。
fn build_nested_inner_leaf_arms_(
    children: &[StructNestedChildDec],
    state_ident: &Ident,
    slot_idents: &[Ident],
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .filter_map(|child| {
            let crate::schema_::NestedInnerElem::Leaf(kind) = child.inner else {
                return None;
            };
            let field_index = child.field_index;
            let slot = &slot_idents[field_index];
            let accum = format_ident!("__nested_inner_{}_", field_index);
            // P3-5d：内层容器可能带显式 allocator，取走累积时需重新构造空容器。
            let inner_new_expr = if child.inner_allocator.is_none_() {
                child.inner_container.new_expr_(&AllocatorKind::None)
            } else {
                let path = child.inner_container.path_tokens_();
                let alloc_expr = child.inner_allocator.alloc_value_self_();
                quote! { #path::new_in(#alloc_expr) }
            };
            let kind_tokens = kind.token_kind();
            let elem_optional = child.elem_optional;
            let inner_elem_optional = child.inner_elem_optional;
            let slot_pattern = if child.field_optional {
                quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
            } else {
                quote! { ::core::option::Option::Some(__vec) }
            };
            let pushed_inner = if elem_optional {
                quote! { ::core::option::Option::Some(__inner_vec) }
            } else {
                quote! { __inner_vec }
            };
            let push_inner = child.container.push_stmt_(quote! { __vec }, pushed_inner);
            let element_expr = build_element_expr_(
                kind,
                child.inner_elem_optional,
                &child.inner_elem_ty,
                alloc_ctx,
            );
            let inner_push = child
                .inner_container
                .push_stmt_(quote! { self.#accum }, quote! { __element });
            let push_none = child.inner_container.push_stmt_(
                quote! { self.#accum },
                quote! { ::core::option::Option::None },
            );
            let null_arm = if child.inner_elem_optional {
                quote! {
                    if matches!(__event, TokenEvent::Null) {
                        #push_none
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                allow_null: true,
                            },
                        );
                    }
                }
            } else {
                quote! {}
            };
            Some(quote! {
                #field_index => {
                    if matches!(__event, TokenEvent::SeqEnd) {
                        let __inner_vec = ::core::mem::replace(&mut self.#accum, #inner_new_expr);
                        match self.#slot.as_mut() {
                            #slot_pattern => {
                                #push_inner
                            }
                            _ => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                        self.state_ = #state_ident::NestedOuterElem(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: ::abs_denco::message::ElemKind::Seq,
                                allow_null: #elem_optional,
                            },
                        );
                    }
                    #null_arm
                    if let TokenEvent::Value { kind, value } = __event {
                        if kind != #kind_tokens {
                            return ::core::result::Result::Err(
                                TrMessageError::WrongType,
                            );
                        }
                        #element_expr
                        #inner_push
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                allow_null: #inner_elem_optional,
                            },
                        );
                    }
                    ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                }
            })
        })
        .collect()
}

/// 生成内层用户类型元素位的分支（路由子机 / 内层序列结束 / 下一个元素）。
fn build_nested_inner_user_arms_(
    children: &[StructNestedChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .filter_map(|child| {
            let crate::schema_::NestedInnerElem::User = child.inner else {
                return None;
            };
            let user = child.user.as_ref().expect("用户类型内层必须有子机槽");
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            let accum = format_ident!("__nested_inner_{}_", field_index);
            // P3-5d：内层容器可能带显式 allocator，取走累积时需重新构造空容器。
            let inner_new_expr = if child.inner_allocator.is_none_() {
                child.inner_container.new_expr_(&AllocatorKind::None)
            } else {
                let path = child.inner_container.path_tokens_();
                let alloc_expr = child.inner_allocator.alloc_value_self_();
                quote! { #path::new_in(#alloc_expr) }
            };
            let user_slot = &user.slot;
            let active_slot = &user.active_slot;
            let helper_ident = format_ident!("__denco_nested_elem_field_{}", field_index);
            let elem_optional = child.elem_optional;
            let inner_elem_optional = child.inner_elem_optional;
            let inner_push_output = if inner_elem_optional {
                child.inner_container.push_stmt_(
                    quote! { self.#accum },
                    quote! { ::core::option::Option::Some(__output) },
                )
            } else {
                child
                    .inner_container
                    .push_stmt_(quote! { self.#accum }, quote! { __output })
            };
            let inner_push_none = child.inner_container.push_stmt_(
                quote! { self.#accum },
                quote! { ::core::option::Option::None },
            );
            let null_arm = if inner_elem_optional {
                quote! {
                    if matches!(__event, TokenEvent::Null) && !self.#active_slot {
                        let _ = self.#user_slot.take();
                        #inner_push_none
                        let __next = self.#helper_ident()?;
                        return ::core::result::Result::Ok(__next);
                    }
                }
            } else {
                quote! {}
            };
            let slot_pattern = if child.field_optional {
                quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
            } else {
                quote! { ::core::option::Option::Some(__vec) }
            };
            let pushed_inner = if elem_optional {
                quote! { ::core::option::Option::Some(__inner_vec) }
            } else {
                quote! { __inner_vec }
            };
            let push_inner = child.container.push_stmt_(quote! { __vec }, pushed_inner);
            Some(quote! {
                #field_index => {
                    #null_arm
                    if matches!(__event, TokenEvent::SeqEnd) && !self.#active_slot {
                        let _ = self.#user_slot.take();
                        let __inner_vec = ::core::mem::replace(&mut self.#accum, #inner_new_expr);
                        match self.#slot.as_mut() {
                            #slot_pattern => {
                                #push_inner
                            }
                            _ => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                        self.state_ = #state_ident::NestedOuterElem(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: ::abs_denco::message::ElemKind::Seq,
                                allow_null: #elem_optional,
                            },
                        );
                    }
                    self.#active_slot = true;
                    let __action = match self.#user_slot.as_mut() {
                        ::core::option::Option::Some(__child) => {
                            __child.on_event(__event)?
                        }
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    if matches!(__action, DecodeAction::Done) {
                        let Some(__child) = self.#user_slot.take() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        let __output = match __child.finish() {
                            ::core::result::Result::Ok(__output) => __output,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                        #inner_push_output
                        let __next = self.#helper_ident()?;
                        return ::core::result::Result::Ok(__next);
                    }
                    ::core::result::Result::Ok(__action)
                }
            })
        })
        .collect()
}

/// 生成 map 内联序列的 value 内层序列头分支（`MapNestedBegin` + `SeqBegin`）。
fn build_map_nested_begin_arms_(
    children: &[StructMapNestedChildDec],
    state_ident: &Ident,
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let accum = format_ident!("__nested_inner_{}_", field_index);
            let inner_new_expr = child.inner_container.new_expr_(&child.inner_allocator);
            let inner_elem_optional = child.inner_elem_optional;
            let inner_begin = match child.inner {
                crate::schema_::NestedInnerElem::Leaf(kind) => {
                    let kind_tokens = kind.token_kind();
                    quote! {
                        self.state_ = #state_ident::MapNestedElem(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                allow_null: #inner_elem_optional,
                            },
                        );
                    }
                }
                crate::schema_::NestedInnerElem::User => {
                    let user = child.user.as_ref().expect("用户类型内层必须有子机槽");
                    let user_slot = &user.slot;
                    let factory_slot = &user.factory_slot;
                    let active_slot = &user.active_slot;
                    let provider_arg = child_factory_provider_arg_(&user.user_ty, alloc_ctx);
                    quote! {
                        self.#user_slot = ::core::option::Option::Some(
                            (self.#factory_slot)(#provider_arg, &self.config_),
                        );
                        let Some(__child) = self.#user_slot.as_ref() else {
                            return ::core::result::Result::Err(
                                ::abs_denco::message::TrMessageError::UnexpectedToken,
                            );
                        };
                        let Some(__elem) = __child.start().elem_kind() else {
                            return ::core::result::Result::Err(
                                ::abs_denco::message::TrMessageError::UnexpectedToken,
                            );
                        };
                        self.#active_slot = false;
                        self.state_ = #state_ident::MapNestedUser(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: __elem,
                                allow_null: #inner_elem_optional,
                            },
                        );
                    }
                }
            };
            quote! {
                #field_index => {
                    if matches!(__event, TokenEvent::SeqBegin { .. }) {
                        self.#accum = #inner_new_expr;
                        #inner_begin
                    }
                    ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                }
            }
        })
        .collect()
}

/// 生成 map 内联序列的内层 leaf 元素位分支（元素值 / 内层结束并插入 entry）。
fn build_map_nested_elem_arms_(
    children: &[StructMapNestedChildDec],
    state_ident: &Ident,
    slot_idents: &[Ident],
    alloc_ctx: &AllocContext,
) -> Vec<TokenStream2> {
    children
        .iter()
        .filter_map(|child| {
            let crate::schema_::NestedInnerElem::Leaf(kind) = child.inner else {
                return None;
            };
            let field_index = child.field_index;
            let slot = &slot_idents[field_index];
            let key_slot = format_ident!("__map_key_{}_", field_index);
            let accum = format_ident!("__nested_inner_{}_", field_index);
            // P3-5d：内层容器可能带显式 allocator，取走累积时需重新构造空容器。
            let inner_new_expr = if child.inner_allocator.is_none_() {
                child.inner_container.new_expr_(&AllocatorKind::None)
            } else {
                let path = child.inner_container.path_tokens_();
                let alloc_expr = child.inner_allocator.alloc_value_self_();
                quote! { #path::new_in(#alloc_expr) }
            };
            let kind_tokens = kind.token_kind();
            let key_tokens = child.key.token_kind();
            let insert = child.container.insert_stmt_(
                quote! { __map },
                quote! { __key },
                quote! { __inner_vec },
            );
            let inner_elem_optional = child.inner_elem_optional;
            let element_expr =
                build_element_expr_(kind, inner_elem_optional, &child.inner_elem_ty, alloc_ctx);
            let inner_push = child
                .inner_container
                .push_stmt_(quote! { self.#accum }, quote! { __element });
            let push_none = child.inner_container.push_stmt_(
                quote! { self.#accum },
                quote! { ::core::option::Option::None },
            );
            let null_arm = if inner_elem_optional {
                quote! {
                    if matches!(__event, TokenEvent::Null) {
                        #push_none
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                allow_null: true,
                            },
                        );
                    }
                }
            } else {
                quote! {}
            };
            Some(quote! {
                #field_index => {
                    if matches!(__event, TokenEvent::SeqEnd) {
                        let __inner_vec = ::core::mem::replace(&mut self.#accum, #inner_new_expr);
                        let __key = match self.#key_slot.take() {
                            ::core::option::Option::Some(__key) => __key,
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                        match self.#slot.as_mut() {
                            ::core::option::Option::Some(__map) => {
                                #insert
                            }
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                        self.state_ = #state_ident::MapKey(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedEntryOrEnd { key: #key_tokens },
                        );
                    }
                    #null_arm
                    if let TokenEvent::Value { kind, value } = __event {
                        if kind != #kind_tokens {
                            return ::core::result::Result::Err(
                                TrMessageError::WrongType,
                            );
                        }
                        #element_expr
                        #inner_push
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedElemOrEnd {
                                elem: ::abs_denco::message::ElemKind::Value(#kind_tokens),
                                allow_null: #inner_elem_optional,
                            },
                        );
                    }
                    ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                }
            })
        })
        .collect()
}

/// 生成 map 内联序列的内层用户类型元素位分支。
fn build_map_nested_user_arms_(
    children: &[StructMapNestedChildDec],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .filter_map(|child| {
            let crate::schema_::NestedInnerElem::User = child.inner else {
                return None;
            };
            let user = child.user.as_ref().expect("用户类型内层必须有子机槽");
            let field_index = child.field_index;
            let slot = format_ident!("__slot_{}_", field_index);
            let key_slot = format_ident!("__map_key_{}_", field_index);
            let accum = format_ident!("__nested_inner_{}_", field_index);
            // P3-5d：内层容器可能带显式 allocator，取走累积时需重新构造空容器。
            let inner_new_expr = if child.inner_allocator.is_none_() {
                child.inner_container.new_expr_(&AllocatorKind::None)
            } else {
                let path = child.inner_container.path_tokens_();
                let alloc_expr = child.inner_allocator.alloc_value_self_();
                quote! { #path::new_in(#alloc_expr) }
            };
            let user_slot = &user.slot;
            let active_slot = &user.active_slot;
            let key_tokens = child.key.token_kind();
            let helper_ident = format_ident!("__denco_map_nested_elem_field_{}", field_index);
            let inner_elem_optional = child.inner_elem_optional;
            let inner_push_output = if inner_elem_optional {
                child.inner_container.push_stmt_(
                    quote! { self.#accum },
                    quote! { ::core::option::Option::Some(__output) },
                )
            } else {
                child
                    .inner_container
                    .push_stmt_(quote! { self.#accum }, quote! { __output })
            };
            let inner_push_none = child.inner_container.push_stmt_(
                quote! { self.#accum },
                quote! { ::core::option::Option::None },
            );
            let null_arm = if inner_elem_optional {
                quote! {
                    if matches!(__event, TokenEvent::Null) && !self.#active_slot {
                        let _ = self.#user_slot.take();
                        #inner_push_none
                        let __next = self.#helper_ident()?;
                        return ::core::result::Result::Ok(__next);
                    }
                }
            } else {
                quote! {}
            };
            let insert = child.container.insert_stmt_(
                quote! { __map },
                quote! { __key },
                quote! { __inner_vec },
            );
            Some(quote! {
                #field_index => {
                    #null_arm
                    if matches!(__event, TokenEvent::SeqEnd) && !self.#active_slot {
                        let _ = self.#user_slot.take();
                        let __inner_vec = ::core::mem::replace(&mut self.#accum, #inner_new_expr);
                        let __key = match self.#key_slot.take() {
                            ::core::option::Option::Some(__key) => __key,
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                        match self.#slot.as_mut() {
                            ::core::option::Option::Some(__map) => {
                                #insert
                            }
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                        self.state_ = #state_ident::MapKey(#field_index);
                        return ::core::result::Result::Ok(
                            DecodeAction::NeedEntryOrEnd { key: #key_tokens },
                        );
                    }
                    self.#active_slot = true;
                    let __action = match self.#user_slot.as_mut() {
                        ::core::option::Option::Some(__child) => {
                            __child.on_event(__event)?
                        }
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    if matches!(__action, DecodeAction::Done) {
                        let Some(__child) = self.#user_slot.take() else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        let __output = match __child.finish() {
                            ::core::result::Result::Ok(__output) => __output,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                        #inner_push_output
                        let __next = self.#helper_ident()?;
                        return ::core::result::Result::Ok(__next);
                    }
                    ::core::result::Result::Ok(__action)
                }
            })
        })
        .collect()
}
