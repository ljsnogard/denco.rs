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
    StructSchema, TypeSchema, TypeShape, UntaggedSchema, VariantShape,
};

/// 生成解码侧代码（trait impl + inherent 入口）。
pub(crate) fn expand_decode_(schema: &TypeSchema) -> Result<TokenStream2> {
    // 类型级 `decode_as` / `as`：整个类型直接转发给适配器（不生成字段 schema 的
    // parser）；`TrDecode` impl 与 inherent `denco_decoder` / `denco_decoder_in`
    // 都转发给适配器。
    if schema.decode_adapter_.is_some() {
        return Ok(expand_adapter_decode_(schema));
    }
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
    if schema.needs_parent_ctx_() && schema.allocator_params_().len() >= 2usize {
        return Err(Error::new_spanned(
            &schema.ident,
            "denco derive 的解码适配器字段 / 泛型委托字段要求类型有 0 或 1 个 allocator 类型参数；≥2 个 allocator 时无法确定子上下文 allocator 来源",
        ));
    }
    if let Some(untagged) = &schema.untagged {
        return expand_untagged_decode_(schema, untagged);
    }
    match &schema.shape {
        TypeShape::Struct(struct_schema) if struct_schema.tuple_ => {
            crate::tuple_::expand_tuple_struct_decode_(schema, struct_schema)
        }
        TypeShape::Struct(struct_schema) => expand_struct_decode_(schema, struct_schema),
        TypeShape::Enum(enum_schema) => expand_enum_decode_(schema, enum_schema),
    }
}

/// 生成类型级解码适配器的转发入口与 `TrDecode` impl。
///
/// 不生成字段 schema 的 parser：`TrDecode` 直接转发给适配器；inherent
/// `denco_decoder` / `denco_decoder_in`（含隐藏 provider 入口）按适配器的
/// `Alloc` 构造上下文后转发：
///
/// - 0 个 allocator 参数：`DecodeCtx<Global, DefaultProvider>`（要求适配器
///   `Alloc = Global`，叶子 / `DisplayFromStr` / `FromInto` 等）；
/// - 1 个 allocator 参数：`denco_decoder` 用 `DecodeCtx<A, DefaultProvider>`
///   （要求 `A: Default` 且适配器 `Alloc = A`）；`denco_decoder_in` /
///   `__denco_decoder_in_` 用 `DecodeCtx<A, ValueProvider<A>>` / provider
///   （`A: Clone`，适配器 `Alloc = A`，如 `Vec<Hex>` / `Hex` 对 `Vec<u8, A>`）；
/// - ≥2 个 allocator 参数：不生成 `TrDecode`；inherent `denco_decoder` 按
///   `Global` 上下文转发（仅当适配器 `Alloc = Global` 时可用），不生成
///   `denco_decoder_in`。
fn expand_adapter_decode_(schema: &TypeSchema) -> TokenStream2 {
    let self_ty = schema.self_ty_tokens_();
    let decoder_name = &schema.decoder_name;
    let adapter = schema
        .decode_adapter_
        .as_ref()
        .expect("类型级解码适配器必须存在");
    let entry_impl_params = schema.decode_entry_impl_params_();
    let user_generic_args = schema.generic_args_();
    let use_tokens = if user_generic_args.is_empty() {
        quote! {}
    } else {
        quote! { #(#user_generic_args),* }
    };
    let user_where = schema.user_where_predicates_();
    let entry_where = schema_::where_tokens_(&user_where);
    let allocators = schema.allocator_params_();
    let decode_expr = |ctx: TokenStream2| -> TokenStream2 {
        quote! {
            <#adapter as ::abs_denco::message::TrDecode<#self_ty>>::decoder_with_ctx(#ctx)
        }
    };
    // 旧入口 `denco_decoder`：0/≥2 allocator 用 Global 上下文；1 allocator 用
    // `A: Default` 的 `DefaultProvider`。
    let old_where = match allocators.as_slice() {
        [allocator] => {
            let mut bounds = vec![quote! { #allocator: ::core::default::Default }];
            bounds.extend(user_where.iter().cloned());
            schema_::where_tokens_(&bounds)
        }
        _ => quote! {},
    };
    let old_body = match allocators.as_slice() {
        [allocator] => {
            let ctx = quote! {
                ::abs_denco::message::DecodeCtx::<
                    #allocator,
                    ::abs_denco::message::__alloc::DefaultProvider,
                >::default_alloc(*config)
            };
            decode_expr(ctx)
        }
        _ => {
            let ctx = quote! {
                ::abs_denco::message::DecodeCtx::<
                    ::abs_denco::allocator::Global,
                    ::abs_denco::message::__alloc::DefaultProvider,
                >::default_alloc(*config)
            };
            decode_expr(ctx)
        }
    };
    let (public_in_entry, hidden_entry) = match allocators.as_slice() {
        [allocator] => {
            let decoder_in_name = format_ident!("{}_in", schema.decoder_name);
            let in_where = {
                let mut bounds = vec![quote! { #allocator: ::core::clone::Clone }];
                bounds.extend(user_where.iter().cloned());
                schema_::where_tokens_(&bounds)
            };
            let in_body = decode_expr(quote! {
                ::abs_denco::message::DecodeCtx::<
                    #allocator,
                    ::abs_denco::message::__alloc::ValueProvider<#allocator>,
                >::value(*config, alloc)
            });
            let public_in_entry = quote! {
                /// 构造格式无关的解码 parser（显式 allocator；类型级适配器转发）。
                #[automatically_derived]
                pub fn #decoder_in_name(
                    alloc: #allocator,
                    config: &::abs_denco::message::MessageConfig,
                ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                    + use<#use_tokens>
                #in_where
                {
                    #in_body
                }
            };
            let provider_ty = schema_::provider_generic_ident_(0);
            let provider_param = schema_::provider_param_ident_(0);
            let hidden_generic_params = schema.decode_provider_params_();
            let mut hidden_use_args: Vec<TokenStream2> = user_generic_args.to_vec();
            hidden_use_args.push(quote! { #provider_ty });
            let hidden_body = decode_expr(quote! {
                ::abs_denco::message::DecodeCtx::<#allocator, #provider_ty>::new(
                    *config,
                    #provider_param,
                )
            });
            let hidden_entry = quote! {
                /// 构造格式无关的解码 parser（显式 provider；derive 生成物内部使用）。
                #[doc(hidden)]
                #[automatically_derived]
                pub fn __denco_decoder_in_<#(#hidden_generic_params),*>(
                    #provider_param: #provider_ty,
                    config: &::abs_denco::message::MessageConfig,
                ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                    + use<#(#hidden_use_args),*>
                #entry_where
                {
                    #hidden_body
                }
            };
            (public_in_entry, hidden_entry)
        }
        _ => (quote! {}, quote! {}),
    };
    let tr_decode_impl = build_tr_decode_impl_(schema, None);
    quote! {
        impl<#(#entry_impl_params),*> #self_ty
        #entry_where
        {
            /// 构造格式无关的解码 parser（类型级适配器转发）。
            #[automatically_derived]
            pub fn #decoder_name(
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                + use<#use_tokens>
            #old_where
            {
                #old_body
            }

            #public_in_entry
            #hidden_entry
        }

        #tr_decode_impl
    }
}

/// 生成 untagged enum 的 parser：`NeedValueOneOf { 各 variant kind 的并集 }`，
/// 事件按具体 kind 构造 variant，完成即 `Done`。
fn expand_untagged_decode_(schema: &TypeSchema, untagged: &UntaggedSchema) -> Result<TokenStream2> {
    let ident = &schema.ident;
    let decoder_ident = format_ident!("__DencoDecode{}", ident);
    let tag_width = schema.tag_width.tokens();
    let decoder_name = &schema.decoder_name;
    let self_ty = schema.self_ty_tokens_();
    let user_generic_args = schema.generic_args_();
    let provider_allocators: Vec<&Ident> = schema.allocator_params_();
    let provider_generic_idents: Vec<Ident> = schema.decode_provider_args_();
    let provider_field_idents: Vec<Ident> = (0usize..provider_allocators.len())
        .map(schema_::provider_field_ident_)
        .collect();
    let provider_param_idents: Vec<Ident> = (0usize..provider_allocators.len())
        .map(schema_::provider_param_ident_)
        .collect();

    // kind 并集：`TokenKindMask::A.union(TokenKindMask::B)...`。
    let kinds: Vec<LeafKind> = untagged
        .variants
        .iter()
        .map(|variant| {
            variant
                .payload
                .as_ref()
                .map(|payload| payload.kind)
                .unwrap_or(LeafKind::Unit)
        })
        .collect();
    let Some(first_kind) = kinds.first().copied() else {
        return Err(Error::new_spanned(
            ident,
            "untagged enum 至少需要一个 variant",
        ));
    };
    let first_mask = first_kind.mask_token();
    let rest_masks: Vec<TokenStream2> = kinds
        .iter()
        .skip(1)
        .map(|kind| {
            let mask = kind.mask_token();
            quote! { .union(#mask) }
        })
        .collect();

    let mut value_arms: Vec<TokenStream2> = Vec::new();
    for variant in &untagged.variants {
        let variant_ident = &variant.ident;
        match &variant.payload {
            None => {
                value_arms.push(quote! {
                    ::abs_denco::message::TokenEvent::Value {
                        kind: ::abs_denco::message::TokenKind::Unit,
                        value: ::abs_denco::message::ValueRef::Null,
                    } => {
                        self.output_ =
                            ::core::option::Option::Some(#ident::#variant_ident);
                        ::core::result::Result::Ok(
                            ::abs_denco::message::DecodeAction::Done,
                        )
                    }
                });
            }
            Some(payload) => {
                let kind = payload.kind;
                let kind_token = kind.token_kind();
                let value_token = kind.value_variant();
                let construct = match kind {
                    LeafKind::Unit => quote! { #ident::#variant_ident(()) },
                    LeafKind::String => {
                        let alloc = payload.allocator.alloc_value_self_();
                        quote! {
                            #ident::#variant_ident(
                                ::abs_str::str_alloc::String::from_str_in(
                                    __payload,
                                    #alloc,
                                ),
                            )
                        }
                    }
                    LeafKind::Bytes => {
                        let alloc = payload.allocator.alloc_value_self_();
                        let ty = &payload.ty;
                        quote! {
                            {
                                let mut __bytes: #ty =
                                    ::abs_denco::allocator::Vec::with_capacity_in(
                                        __payload.len(),
                                        #alloc,
                                    );
                                __bytes.extend_from_slice(__payload);
                                #ident::#variant_ident(__bytes)
                            }
                        }
                    }
                    _ => quote! { #ident::#variant_ident(__payload) },
                };
                value_arms.push(quote! {
                    ::abs_denco::message::TokenEvent::Value {
                        kind: #kind_token,
                        value: #value_token(__payload),
                    } => {
                        self.output_ = ::core::option::Option::Some(#construct);
                        ::core::result::Result::Ok(
                            ::abs_denco::message::DecodeAction::Done,
                        )
                    }
                });
            }
        }
    }

    let provider_field_decls: Vec<TokenStream2> = provider_field_idents
        .iter()
        .zip(&provider_generic_idents)
        .map(|(field, generic)| {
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
    let machine_where = schema_::where_tokens_(&schema.machine_where_predicates_());
    let entry_where = schema_::where_tokens_(&schema.user_where_predicates_());
    let old_entry_doc = old_entry_doc_tokens_(schema);
    let no_child_ctor_args = ChildCtorArgs {
        global_: Vec::new(),
        provider_: Vec::new(),
        ctx_: Vec::new(),
    };
    // 自由 map 的 key 契约：只有「全部 variant 都是 String / 整数叶子」的无 tag
    // enum 才生成 `TrMapKey`。其它形状不生成，把这种 enum 放进 map key 位置会在
    // 派生处得到 trait 未实现的编译错误。
    let key_eligible = !untagged.variants.is_empty()
        && untagged.variants.iter().all(|variant| {
            variant
                .payload
                .as_ref()
                .map(|payload| schema_::is_map_key_kind_(payload.kind))
                .unwrap_or(false)
        });
    let map_key_impl = if key_eligible {
        let mut key_arms: Vec<TokenStream2> = Vec::new();
        for variant in &untagged.variants {
            let variant_ident = &variant.ident;
            let Some(payload) = &variant.payload else {
                continue;
            };
            let kind = payload.kind;
            let kind_token = kind.token_kind();
            let value_token = kind.encode_value_variant_();
            let value_expr = match kind {
                LeafKind::String => quote! { &**__key },
                _ => quote! { *__key },
            };
            key_arms.push(quote! {
                #ident::#variant_ident(__key) => (
                    #kind_token,
                    #value_token(#value_expr),
                ),
            });
        }
        let key_kinds = quote! { #first_mask #(#rest_masks)* };
        quote! {
            #[automatically_derived]
            impl<#(#entry_impl_params),*> ::abs_denco::message::TrMapKey for #self_ty
            #entry_where
            {
                const KINDS: ::abs_denco::message::TokenKindMask = #key_kinds;

                fn key_ref(
                    &self,
                ) -> (
                    ::abs_denco::message::TokenKind,
                    ::abs_denco::message::EncodeValue<'_>,
                ) {
                    match self {
                        #(#key_arms)*
                    }
                }
            }
        }
    } else {
        quote! {}
    };
    let entry_tokens =
        build_decode_entry_tokens_(schema, &decoder_ident, &no_child_ctor_args, &[], None);
    // untagged 分支此前绕过了公共的 `TrDecode` impl（#14 要求每个派生类型都有），
    // 这里补齐：`TrMapKey` 以 `TrDecode` 为父 trait，map key 也依赖它构造 key 子机。
    let tr_decode_impl = build_tr_decode_impl_(schema, None);
    let old_entry_where = &entry_tokens.old_where;
    let old_entry_body = &entry_tokens.old_body;
    let public_in_entry = &entry_tokens.public_in_entry;
    let hidden_entry = &entry_tokens.hidden_entry;
    let trait_impl_where = &entry_tokens.trait_impl_where;
    let struct_generic_params = schema.decode_machine_params_();
    let struct_generic_args = schema.decode_machine_args_();

    Ok(quote! {
        #[allow(non_camel_case_types)]
        struct #decoder_ident<#(#struct_generic_params),*> #machine_where {
            output_: ::core::option::Option<#self_ty>,
            #(#provider_field_decls)*
        }

        impl<#(#struct_generic_params),*> #decoder_ident<#(#struct_generic_args),*>
        #machine_where
        {
            #[allow(clippy::too_many_arguments)]
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #(#provider_new_params)*
            ) -> Self {
                let _ = config;
                #decoder_ident {
                    output_: ::core::option::Option::None,
                    #(#provider_field_inits)*
                }
            }
        }

        #[automatically_derived]
        impl<#(#struct_generic_params),*> ::abs_denco::message::TrMessageDecoder
            for #decoder_ident<#(#struct_generic_args),*>
        #trait_impl_where
        {
            type Output = #self_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                ::abs_denco::message::DecodeAction::NeedValueOneOf {
                    kinds: #first_mask #(#rest_masks)*,
                }
            }

            fn on_event(
                &mut self,
                __event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                match __event {
                    #(#value_arms,)*
                    _ => ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    ),
                }
            }

            fn finish(mut self) -> ::core::result::Result<#self_ty, Self> {
                match self.output_.take() {
                    ::core::option::Option::Some(__output) => {
                        ::core::result::Result::Ok(__output)
                    }
                    ::core::option::Option::None => {
                        ::core::result::Result::Err(self)
                    }
                }
            }
        }

        impl<#(#entry_impl_params),*> #self_ty
        #entry_where
        {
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

        #tr_decode_impl

        #map_key_impl
    })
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

/// parser 中父上下文字段的类型 tokens（仅 `needs_parent_ctx_` 为真时使用）。
///
/// - 0 allocator 且无泛型委托：`DecodeCtx<Global, DefaultProvider>`；
/// - 0 allocator 且有泛型委托：泛型 `__C`（`TrDecode::decoder_with_ctx` 原样传入）；
/// - 1 allocator：`DecodeCtx<A, __P_0>`（由 provider 泛型构造）。
fn parent_ctx_ty_tokens_(schema: &TypeSchema) -> TokenStream2 {
    match schema.allocator_params_().as_slice() {
        [] => {
            if schema.parent_ctx_is_generic_() {
                quote! { __C }
            } else {
                quote! {
                    ::abs_denco::message::DecodeCtx<
                        ::abs_denco::allocator::Global,
                        ::abs_denco::message::__alloc::DefaultProvider,
                    >
                }
            }
        }
        [allocator] => {
            let provider = schema_::provider_generic_ident_(0);
            quote! { ::abs_denco::message::DecodeCtx<#allocator, #provider> }
        }
        _ => quote! { () },
    }
}

/// 生成适配器解码子机的构造表达式（在入口体内、`__ctx` 为父上下文变量）。
fn adapter_decode_ctor_expr_(
    adapter: &Type,
    field_ty: &Type,
    parent_alloc: &TokenStream2,
) -> TokenStream2 {
    quote! {
        <#adapter as ::abs_denco::message::TrDecode<#field_ty>>::decoder_with_ctx(
            <#adapter as ::abs_denco::message::AdapterDecode<#parent_alloc, #field_ty>>::decode_ctx(
                &__ctx,
            ),
        )
    }
}

/// 生成泛型委托字段的解码子机构造表达式（`B` 自身 codec，父上下文克隆传入）。
fn delegate_decode_ctor_expr_(ty: &Type) -> TokenStream2 {
    quote! {
        <#ty as ::abs_denco::message::TrDecode>::decoder_with_ctx(__ctx.clone())
    }
}

/// 解码 parser 的泛型参数（在 `decode_machine_params_` 基础上按需追加父上下文
/// 泛型 `__C`）。
fn decode_machine_params_with_ctx_(schema: &TypeSchema) -> Vec<TokenStream2> {
    let mut params = schema.decode_machine_params_();
    if schema.parent_ctx_is_generic_() {
        let parent_alloc = schema.parent_alloc_tokens_();
        params.push(quote! {
            __C: ::abs_denco::message::TrDecodeCtx<Alloc = #parent_alloc>
        });
    }
    params
}

/// 解码 parser 的泛型实参（与 [`decode_machine_params_with_ctx_`] 对齐）。
fn decode_machine_args_with_ctx_(schema: &TypeSchema) -> Vec<TokenStream2> {
    let mut args = schema.decode_machine_args_();
    if schema.parent_ctx_is_generic_() {
        args.push(quote! { __C });
    }
    args
}

/// 缺失字段取值表达式（仅适配器字段与泛型委托字段使用）。
///
/// 优先级：`#[denco(default)]` 已在调用方处理（`unwrap_or_default`）→ codec
/// `initial_value(&child_ctx)` → `MissingField`。显式 null 不会走到这里。
fn missing_field_value_expr_(
    field: &FieldSchema,
    slot: &Ident,
    parent_alloc: &TokenStream2,
) -> TokenStream2 {
    let initial = if let Some(adapter) = &field.adapter_.decode_ {
        let ty = &field.ty;
        let child_ctx = quote! {
            <#adapter as ::abs_denco::message::AdapterDecode<#parent_alloc, #ty>>::decode_ctx(
                &self.ctx_,
            )
        };
        quote! {
            {
                let __child_ctx = #child_ctx;
                <#adapter as ::abs_denco::message::TrDecode<#ty>>::initial_value(&__child_ctx)
            }
        }
    } else {
        let ty = &field.ty;
        quote! {
            <#ty as ::abs_denco::message::TrDecode>::initial_value(&self.ctx_)
        }
    };
    quote! {
        match self.#slot.take() {
            ::core::option::Option::Some(__value) => __value,
            ::core::option::Option::None => {
                match #initial {
                    ::core::option::Option::Some(__initial) => __initial,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::MissingField,
                        );
                    }
                }
            }
        }
    }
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
    all_child_ctor_args: &ChildCtorArgs,
    extra_bounds: &[TokenStream2],
    delegate: Option<&DelegateDecode>,
) -> DecodeEntryTokens {
    let child_ctor_args_global = &all_child_ctor_args.global_;
    let child_ctor_args_provider = &all_child_ctor_args.provider_;
    let provider_allocators: Vec<&Ident> = schema.allocator_params_();
    let provider_generic_idents: Vec<Ident> = schema.decode_provider_args_();
    let provider_param_idents: Vec<Ident> = (0usize..provider_allocators.len())
        .map(schema_::provider_param_ident_)
        .collect();
    // 用户 `where` 谓词（`Self` 重写为用户类型）+ 保守的 allocator 生命周期
    // 约束 + 调用方追加的额外约束（如 P3-5a 借用切片元素的 `T: 'l`）+ 泛型
    // 委托的 `TrDecode` / allocator 约束。四者都进入 trait impl 与入口 where。
    let mut common_bounds = schema.machine_where_predicates_();
    common_bounds.extend(schema.allocator_outlives_bounds_());
    common_bounds.extend(extra_bounds.iter().cloned());
    if let Some(delegate) = delegate {
        common_bounds.extend(delegate.base_bounds_.iter().cloned());
    }
    let trait_impl_where = schema_::where_tokens_(&common_bounds);
    if provider_allocators.is_empty() {
        if let Some(delegate) = delegate {
            // 0 allocator 父类型：旧入口只能用 Global 构造委托子机；
            // `TrDecode` 走隐藏 ctx 入口，允许子机使用任意 `B::Alloc`。
            let mut old_bounds = common_bounds.clone();
            old_bounds.extend(delegate.global_bounds_.iter().cloned());
            let old_where = schema_::where_tokens_(&old_bounds);
            let old_body = quote! {
                Self::__denco_decoder_ctx_(
                    ::abs_denco::message::DecodeCtx::value(
                        *config,
                        ::abs_denco::allocator::Global,
                    ),
                )
            };
            let hidden_entry = delegate_ctx_entry_(
                schema,
                decoder_ident,
                all_child_ctor_args,
                delegate,
                &common_bounds,
            );
            return DecodeEntryTokens {
                old_where,
                old_body,
                public_in_entry: quote! {},
                hidden_entry,
                trait_impl_where,
            };
        }
        let (ctx_bind, ctx_arg) = if schema.needs_parent_ctx_() {
            (
                quote! {
                    let __ctx =
                        ::abs_denco::message::DecodeCtx::<
                            ::abs_denco::allocator::Global,
                            ::abs_denco::message::__alloc::DefaultProvider,
                        >::default_alloc(*config);
                },
                quote! { __ctx, },
            )
        } else {
            (quote! {}, quote! {})
        };
        return DecodeEntryTokens {
            old_where: trait_impl_where.clone(),
            old_body: quote! {
                #ctx_bind
                #decoder_ident::new_(*config, #(#child_ctor_args_global,)* #ctx_arg)
            },
            public_in_entry: quote! {},
            hidden_entry: quote! {},
            trait_impl_where,
        };
    }
    let mut old_bounds = schema.allocator_default_bounds_();
    old_bounds.extend(common_bounds.iter().cloned());
    let old_where = schema_::where_tokens_(&old_bounds);
    let hidden_where = trait_impl_where.clone();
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
    let (ctx_bind, ctx_arg) = if schema.needs_parent_ctx_() {
        let allocator = provider_allocators[0usize];
        let provider_generic = &provider_generic_idents[0usize];
        let provider_param = &provider_param_idents[0usize];
        (
            quote! {
                let __ctx: ::abs_denco::message::DecodeCtx<#allocator, #provider_generic> =
                    ::abs_denco::message::DecodeCtx::new(*config, #provider_param.clone());
            },
            quote! { __ctx, },
        )
    } else {
        (quote! {}, quote! {})
    };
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
            #ctx_bind
            // 注意求值顺序：子机 ctor 实参会克隆 provider，因此必须先于「把
            // provider 值移动进 `new_` 的形参」求值（形参顺序见 `new_` 定义）。
            #decoder_ident::new_(
                *config,
                #(#child_ctor_args_provider,)*
                #ctx_arg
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
        in_bounds.extend(common_bounds.iter().cloned());
        let in_where = schema_::where_tokens_(&in_bounds);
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

/// 生成 0 allocator 父类型的隐藏 ctx 入口（供 `TrDecode` 注入任意 `B::Alloc`）。
fn delegate_ctx_entry_(
    schema: &TypeSchema,
    decoder_ident: &Ident,
    all_child_ctor_args: &ChildCtorArgs,
    delegate: &DelegateDecode,
    common_bounds: &[TokenStream2],
) -> TokenStream2 {
    let alloc_ty = delegate
        .alloc_ty_
        .as_ref()
        .expect("0 allocator 的委托必须有 Alloc 类型");
    let child_ctor_args_ctx = &all_child_ctor_args.ctx_;
    let user_generic_args = schema.generic_args_();
    quote! {
        /// 构造格式无关的解码 parser（显式 ctx；derive 生成物内部使用）。
        #[doc(hidden)]
        #[automatically_derived]
        pub fn __denco_decoder_ctx_<__C>(
            __ctx: __C,
        ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
            + use<#(#user_generic_args,)* __C>
        where
            __C: ::abs_denco::message::TrDecodeCtx<Alloc = #alloc_ty>,
            #(#common_bounds,)*
        {
            let __config =
                ::abs_denco::message::TrDecodeCtx::message_config(&__ctx);
            #decoder_ident::new_(
                __config,
                #(#child_ctor_args_ctx,)*
                __ctx,
            )
        }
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

/// 生成用户类型上的 `TrDecode` impl（0 / 1 allocator）。
///
/// 0 个 allocator：`type Alloc = Global`，走旧入口 `denco_decoder`；
/// 1 个 allocator：`type Alloc = A`，走隐藏 provider 入口
/// `__denco_decoder_in_`，由 `TrDecodeCtx::Provider` 决定 allocator 来源
/// （`DefaultProvider` / `ValueProvider`），因此 impl 本身不要求
/// `A: Default` 或 `A: Clone`；
/// ≥2 个 allocator：本次不生成（一个 `Alloc` / 一个 `Provider` 无法表达两个
/// 独立 arena），`TrEncode` 不受影响。
///
/// 生成物只追加 trait impl，不触碰 parser 状态机。
pub(super) fn build_tr_decode_impl_(
    schema: &TypeSchema,
    delegate: Option<&DelegateDecode>,
) -> TokenStream2 {
    let self_ty = schema.self_ty_tokens_();
    let impl_params = schema.decode_entry_impl_params_();
    let generics = if impl_params.is_empty() {
        quote! {}
    } else {
        quote! { <#(#impl_params),*> }
    };
    // 类型级 `decode_as` / `as`：`TrDecode` 直接转发给适配器，不展开自身 schema。
    // `Alloc` 取适配器的 `Alloc`（适配器可能把目标类型映射到不同的 allocator）；
    // `initial_value` 一并转发，使该类型作为父字段缺失时仍遵循适配器缺省语义。
    if let Some(adapter) = &schema.decode_adapter_ {
        let where_clause = schema_::where_tokens_(&schema.user_where_predicates_());
        return quote! {
            #[automatically_derived]
            impl #generics ::abs_denco::message::TrDecode for #self_ty
            #where_clause
            {
                type Alloc =
                    <#adapter as ::abs_denco::message::TrDecode<#self_ty>>::Alloc;

                fn decoder_with_ctx<__C>(
                    ctx: __C,
                ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                where
                    __C: ::abs_denco::message::TrDecodeCtx<Alloc = Self::Alloc>,
                {
                    <#adapter as ::abs_denco::message::TrDecode<#self_ty>>::decoder_with_ctx(
                        ctx,
                    )
                }

                fn initial_value<__C>(ctx: &__C) -> ::core::option::Option<Self>
                where
                    __C: ::abs_denco::message::TrDecodeCtx<Alloc = Self::Alloc>,
                {
                    <#adapter as ::abs_denco::message::TrDecode<#self_ty>>::initial_value(
                        ctx,
                    )
                }
            }
        };
    }
    let decoder_name = &schema.decoder_name;
    let allocators = schema.allocator_params_();
    let user_where = schema.user_where_predicates_();
    match allocators.as_slice() {
        [] => {
            if let Some(delegate) = delegate {
                // 0 allocator 父类型 + 委托：`type Alloc` 由子机决定，经隐藏
                // ctx 入口把父 ctx 原样转交给子机（共享父 ctx）。
                let alloc_ty = delegate
                    .alloc_ty_
                    .as_ref()
                    .expect("0 allocator 的委托必须有 Alloc 类型");
                let mut impl_bounds = user_where;
                impl_bounds.extend(delegate.base_bounds_.iter().cloned());
                let where_clause = schema_::where_tokens_(&impl_bounds);
                quote! {
                    #[automatically_derived]
                    impl #generics ::abs_denco::message::TrDecode for #self_ty
                    #where_clause
                    {
                        type Alloc = #alloc_ty;

                        fn decoder_with_ctx<__C>(
                            ctx: __C,
                        ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                        where
                            __C: ::abs_denco::message::TrDecodeCtx<Alloc = Self::Alloc>,
                        {
                            Self::__denco_decoder_ctx_(ctx)
                        }
                    }
                }
            } else {
                let zero_alloc_where = schema_::where_tokens_(&user_where);
                quote! {
                    #[automatically_derived]
                    impl #generics ::abs_denco::message::TrDecode for #self_ty
                    #zero_alloc_where
                    {
                        type Alloc = ::abs_denco::allocator::Global;

                        fn decoder_with_ctx<__C>(
                            ctx: __C,
                        ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                        where
                            __C: ::abs_denco::message::TrDecodeCtx<Alloc = Self::Alloc>,
                        {
                            let __config =
                                ::abs_denco::message::TrDecodeCtx::message_config(&ctx);
                            Self::#decoder_name(&__config)
                        }
                    }
                }
            }
        }
        [allocator] => {
            let mut impl_bounds = user_where;
            impl_bounds.extend(schema.allocator_outlives_bounds_());
            if let Some(delegate) = delegate {
                impl_bounds.extend(delegate.base_bounds_.iter().cloned());
            }
            let where_clause = schema_::where_tokens_(&impl_bounds);
            quote! {
                #[automatically_derived]
                impl #generics ::abs_denco::message::TrDecode for #self_ty
                #where_clause
                {
                    type Alloc = #allocator;

                    fn decoder_with_ctx<__C>(
                        ctx: __C,
                    ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                    where
                        __C: ::abs_denco::message::TrDecodeCtx<Alloc = Self::Alloc>,
                    {
                        let __provider =
                            ::abs_denco::message::TrDecodeCtx::provider(&ctx);
                        let __config =
                            ::abs_denco::message::TrDecodeCtx::message_config(&ctx);
                        Self::__denco_decoder_in_(__provider, &__config)
                    }
                }
            }
        }
        _ => quote! {},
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

/// 泛型委托（`Wire::Delegate`）的解码入口信息。
///
/// 子机在入口构造：0 allocator 父类型用 `B::Alloc`（由 `TrDecodeCtx` 提供），
/// 1 allocator 父类型要求 `B::Alloc = A` 并使用父 provider。
pub(super) struct DelegateDecode {
    /// 0 allocator 父类型的 `TrDecode::Alloc`（`<B1 as TrDecode>::Alloc`）；
    /// 1 allocator 父类型为 `None`（用父的 `A`）。
    pub(super) alloc_ty_: Option<TokenStream2>,
    /// 基础约束（所有入口 / trait impl 共用）。
    pub(super) base_bounds_: Vec<TokenStream2>,
    /// 0 allocator 父类型旧入口 `denco_decoder` 的额外 `Alloc = Global` 约束。
    pub(super) global_bounds_: Vec<TokenStream2>,
}

/// 三个入口路径下的子机构造实参（顺序与 parser `new_` 的 child 参数一致）。
struct ChildCtorArgs {
    /// 0 allocator 父类型的 `denco_decoder`：`DecodeCtx::value(config, Global)`。
    global_: Vec<TokenStream2>,
    /// 1 allocator 父类型的隐藏 provider 入口。
    provider_: Vec<TokenStream2>,
    /// 0 allocator 父类型的隐藏 ctx 入口。
    ctx_: Vec<TokenStream2>,
}

/// 解析泛型委托的 allocator 策略并生成约束 / 构造表达式。
pub(super) fn delegate_decode_(schema: &TypeSchema) -> Result<Option<DelegateDecode>> {
    let types = schema.delegate_types_();
    if types.is_empty() {
        return Ok(None);
    }
    let allocators = schema.allocator_params_();
    let first = &types[0];
    // 按声明类型去重后再生成约束：同一个 `B` 出现在多个 payload 位置时，
    // 重复的 `B: TrDecode<Alloc = <B as TrDecode>::Alloc>` 会造成 trait 求解
    // 循环（E0275）。
    let mut unique_types: Vec<&Type> = Vec::new();
    for ty in &types {
        let ty_tokens = quote! { #ty }.to_string();
        if !unique_types
            .iter()
            .any(|existing| quote! { #existing }.to_string() == ty_tokens)
        {
            unique_types.push(ty);
        }
    }
    let mut alloc_ty_ = None;
    let mut base_bounds_ = Vec::new();
    let mut global_bounds_ = Vec::new();
    match allocators.as_slice() {
        [] => {
            alloc_ty_ = Some(quote! {
                <#first as ::abs_denco::message::TrDecode>::Alloc
            });
            for (index, ty) in unique_types.iter().enumerate() {
                base_bounds_.push(quote! {
                    #ty: ::abs_denco::message::TrDecode
                });
                if index > 0usize {
                    base_bounds_.push(quote! {
                        #ty: ::abs_denco::message::TrDecode<
                            Alloc = <#first as ::abs_denco::message::TrDecode>::Alloc,
                        >
                    });
                }
                global_bounds_.push(quote! {
                    #ty: ::abs_denco::message::TrDecode<
                        Alloc = ::abs_denco::allocator::Global,
                    >
                });
            }
        }
        [allocator] => {
            for ty in &unique_types {
                base_bounds_.push(quote! {
                    #ty: ::abs_denco::message::TrDecode<Alloc = #allocator>
                });
            }
        }
        _ => {
            return Err(Error::new_spanned(
                &schema.ident,
                "denco derive 的泛型委托字段要求类型有 0 或 1 个 allocator 类型参数；≥2 个 allocator 无法确定子机 allocator 来源",
            ));
        }
    }
    Ok(Some(DelegateDecode {
        alloc_ty_,
        base_bounds_,
        global_bounds_,
    }))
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
    /// 是否为泛型委托（`Wire::Delegate`）；此时 `user_ty` 是类型参数 `B`。
    delegate: bool,
    /// 解码适配器类型（`as` / `decode_as`）；`Some` 表示该字段是不透明适配器子机。
    adapter_: Option<Type>,
}

/// 收集 struct 的嵌套用户类型字段（Required / Default / `Option<用户类型>`）。
///
/// 带解码适配器的字段也收集为「不透明子机」：`user_ty` 是字段声明类型，子机
/// 由适配器 trait 工厂构造（见 `new_` 生成物），`optional` 固定为 `false` 以便
/// 走 `Child` 转发路径（显式 null 原样交给适配器，不被父机拦截）。
fn struct_children_decode_(fields: &[FieldSchema]) -> Result<Vec<StructChildDec>> {
    let mut children = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        if let Some(adapter) = &field.adapter_.decode_ {
            let ordinal = children.len();
            children.push(StructChildDec {
                field_index: field.index,
                slot_ident: format_ident!("__child_{}_", ordinal),
                generic_ident: format_ident!("__C{}", ordinal),
                user_ty: field.ty.clone(),
                optional: false,
                wrapper: None,
                allocator: AllocatorKind::None,
                delegate: false,
                adapter_: Some(adapter.clone()),
            });
            continue;
        }
        let delegate = field.node.is_delegate_();
        let (wrapper, user_ty) = if delegate {
            (None, field.ty.clone())
        } else if field.node.is_user_() {
            (None, schema_::inner_user_ty_(&field.ty))
        } else if let Some(container) = field.node.wrapper_user_parts_() {
            (
                Some(container),
                crate::schema_::wrapper_inner_ty_(&field.ty),
            )
        } else {
            continue;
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
            delegate,
            adapter_: None,
        });
    }
    Ok(children)
}

/// 生成 `children` 组在三条入口路径下的构造实参（顺序与 parser `new_` 一致）。
///
/// 泛型委托与解码适配器子机在 parser 的 `new_` 内部由父上下文构造（它们需要
/// 父 ctx 做 `AdapterDecode::decode_ctx` / 共享 provider），因此不在入口实参里。
fn delegate_child_ctor_args_(
    children: &[StructChildDec],
    alloc_ctx: &AllocContext,
    parent_alloc: &TokenStream2,
) -> (Vec<TokenStream2>, Vec<TokenStream2>, Vec<TokenStream2>) {
    let mut global = Vec::with_capacity(children.len());
    let mut provider = Vec::with_capacity(children.len());
    let mut ctx = Vec::with_capacity(children.len());
    for child in children {
        let expr = if let Some(adapter) = &child.adapter_ {
            adapter_decode_ctor_expr_(adapter, &child.user_ty, parent_alloc)
        } else if child.delegate {
            delegate_decode_ctor_expr_(&child.user_ty)
        } else {
            child_ctor_expr_(&child.user_ty, alloc_ctx)
        };
        global.push(expr.clone());
        provider.push(expr.clone());
        ctx.push(expr);
    }
    (global, provider, ctx)
}

/// struct 的 `Vec<用户类型>` 字段子 parser 槽信息。
struct StructVecChildDec {
    field_index: usize,
    child_slot: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    factory_slot: Ident,
    user_ty: Type,
}

/// 取「容器元素 / 数组元素 / 包装内部是借用切片，且切片元素是用户类型」形态的
/// 用户类型 `Inner`（`Vec<&'a [Inner]>` / `[&'a [Inner]; N]` /
/// `Box<&'a [Inner]>` 中的 `Inner`）。
///
/// 仅识别**一层**容器套借用切片；更深的组合（`Vec<Vec<&'a [Inner]>>` 等）返回
/// `None`，由机器接线的「用户类型未接线」错误明确拒绝。
fn container_slice_user_ty_(node: &crate::wire_::Node, ty: &Type) -> Option<Type> {
    let (slice_ty, slice_elem_is_user) = if let Some((_, elem)) = node.seq_parts_() {
        let (_, slice_elem) = elem.slice_parts_()?;
        (schema_::sequence_elem_ty_(ty), slice_elem.is_user_())
    } else if let Some((_, elem)) = node.array_parts_() {
        let (_, slice_elem) = elem.slice_parts_()?;
        (schema_::array_elem_decl_ty_(ty), slice_elem.is_user_())
    } else if let Some((_, inner)) = node.wrapper_parts_() {
        let (_, slice_elem) = inner.slice_parts_()?;
        (schema_::wrapper_inner_ty_(ty), slice_elem.is_user_())
    } else {
        return None;
    };
    // 只有切片元素确实是用户类型（`Wire::User`）才由本收集器接管；leaf 借用
    // 切片（`Vec<&'a [u64]>`）不需要用户子机。
    slice_elem_is_user.then(|| schema_::borrowed_slice_elem_ty_(&slice_ty))
}

/// 收集 struct 的 `Vec<用户类型>` / `Vec<Option<用户类型>>` 字段，以及 S4 新增的
/// 「容器 / 数组 / 包装内部是借用切片，切片元素是用户类型」形态
/// （`Vec<&'a [Inner]>` / `[&'a [Inner]; N]` / `Box<&'a [Inner]>`）。
fn struct_vec_children_decode_(fields: &[FieldSchema]) -> Vec<StructVecChildDec> {
    let mut children = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped || field.adapter_.decode_.is_some() {
            continue;
        }
        let user_ty = if field.node.seq_user_parts_().is_some() {
            schema_::sequence_user_ty_(&field.ty)
        } else if let Some(user_ty) = container_slice_user_ty_(&field.node, &field.ty) {
            user_ty
        } else {
            continue;
        };
        let ordinal = children.len();
        children.push(StructVecChildDec {
            field_index: field.index,
            child_slot: format_ident!("__child_vec_{}_", ordinal),
            generic_ident: format_ident!("__CV{}", ordinal),
            factory_generic_ident: format_ident!("__CVF{}", ordinal),
            factory_slot: format_ident!("__child_vec_factory_{}_", ordinal),
            user_ty,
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
        if field.node.map_user_parts_().is_none()
            || field.presence == Presence::Skipped
            || field.adapter_.decode_.is_some()
        {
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
    /// 用户类型 value 子机（leaf value 为 `None`）。
    user: Option<StructVecMapUserDec>,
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
        let Some((_, _, map_node)) = field.node.seq_map_parts_() else {
            continue;
        };
        if field.presence == Presence::Skipped || field.adapter_.decode_.is_some() {
            continue;
        }
        let ordinal = children.len();
        // 元素可能是 `Option<map>`：先取序列元素类型，再剥掉元素位置的 Option
        // 得到 map 类型本身（map 槽与子机都按内层 map 类型工作）。
        let elem_ty = crate::schema_::sequence_elem_ty_(&field.ty);
        let elem_map_ty = crate::schema_::strip_option_ty_(&elem_ty).clone();
        let user = if map_node.map_user_parts_().is_some() {
            Some(StructVecMapUserDec {
                child_slot: format_ident!("__child_vec_map_{}_", ordinal),
                factory_slot: format_ident!("__child_vec_map_factory_{}_", ordinal),
                generic_ident: format_ident!("__CVM{}", ordinal),
                factory_generic_ident: format_ident!("__CVMF{}", ordinal),
                user_ty: crate::schema_::map_value_ty_(&elem_map_ty),
            })
        } else {
            None
        };
        children.push(StructVecMapChildDec {
            field_index: field.index,
            user,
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
}

/// 收集 struct 的借用切片字段（元素为用户类型）。
fn struct_borrowed_user_slices_decode_(fields: &[FieldSchema]) -> Vec<BorrowedUserSliceDec> {
    let mut out = Vec::new();
    for field in fields {
        if field.node.slice_user_parts_().is_none()
            || field.presence == Presence::Skipped
            || field.adapter_.decode_.is_some()
        {
            continue;
        }
        let ordinal = out.len();
        out.push(BorrowedUserSliceDec {
            field_index: field.index,
            elem_ty: crate::schema_::borrowed_slice_elem_ty_(&field.ty),
            child_slot: format_ident!("__child_bu_{}_", ordinal),
            child_generic: format_ident!("__BU{}", ordinal),
            factory_slot: format_ident!("__child_bu_factory_{}_", ordinal),
            factory_generic: format_ident!("__BUF{}", ordinal),
        });
    }
    out
}

/// struct 的嵌套内联序列字段（`Vec<Vec<T>>` / `Vec<Option<Vec<T>>>` 等，内层
/// 容器与内层元素 `Option` 均已参数化）解码信息。
struct StructNestedChildDec {
    field_index: usize,
    /// 内层用户类型元素的子机槽（内层为 leaf 时为 `None`）。
    user: Option<StructNestedUserDec>,
}

/// 收集 struct 的嵌套内联序列字段。
fn struct_nested_children_decode_(fields: &[FieldSchema]) -> Vec<StructNestedChildDec> {
    let mut out = Vec::new();
    for field in fields {
        let Some((_, inner)) = field.node.seq_nested_parts_() else {
            continue;
        };
        if field.presence == Presence::Skipped || field.adapter_.decode_.is_some() {
            continue;
        }
        let ordinal = out.len();
        let inner_elem = inner.seq_parts_().map(|(_, elem)| elem);
        let user = if inner_elem.is_some_and(|elem| elem.is_user_()) {
            Some(StructNestedUserDec {
                slot: format_ident!("__nested_user_{}_", field.index),
                factory_slot: format_ident!("__nested_user_factory_{}_", field.index),
                generic_ident: format_ident!("__NU{}", ordinal),
                factory_generic_ident: format_ident!("__NUF{}", ordinal),
                active_slot: format_ident!("__nested_user_active_{}_", field.index),
                user_ty: crate::schema_::nested_seq_inner_elem_ty_(&field.ty),
            })
        } else {
            None
        };
        out.push(StructNestedChildDec {
            field_index: field.index,
            user,
        });
    }
    out
}

/// struct 的 map 内联序列字段（`BTreeMap<K, Vec<T>>` 等，内层容器与内层元素
/// `Option` 均已参数化）解码信息。
struct StructMapNestedChildDec {
    field_index: usize,
    /// 内层用户类型元素的子机槽。
    user: Option<StructNestedUserDec>,
}

/// 收集 struct 的 map 内联序列字段。
fn struct_map_nested_children_decode_(fields: &[FieldSchema]) -> Vec<StructMapNestedChildDec> {
    let mut out = Vec::new();
    for field in fields {
        let Some((_, _, inner)) = field.node.map_nested_parts_() else {
            continue;
        };
        if field.presence == Presence::Skipped || field.adapter_.decode_.is_some() {
            continue;
        }
        let ordinal = out.len();
        let inner_elem = inner.seq_parts_().map(|(_, elem)| elem);
        let user = if inner_elem.is_some_and(|elem| elem.is_user_()) {
            Some(StructNestedUserDec {
                slot: format_ident!("__map_nested_user_{}_", field.index),
                factory_slot: format_ident!("__map_nested_user_factory_{}_", field.index),
                generic_ident: format_ident!("__MNU{}", ordinal),
                factory_generic_ident: format_ident!("__MNUF{}", ordinal),
                active_slot: format_ident!("__map_nested_user_active_{}_", field.index),
                user_ty: crate::schema_::map_nested_inner_elem_ty_(&field.ty),
            })
        } else {
            None
        };
        out.push(StructMapNestedChildDec {
            field_index: field.index,
            user,
        });
    }
    out
}

/// 已切换容器子机的 struct 字段接线信息（批次 1–6）。
///
/// S3 起所有支持形态都走可组合容器子机；未接入机器的字段（如字段位置
/// `Option<Box<leaf>>`）仍走扁平内联 arm（见 `build_field_dispatch_arms_`）。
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
/// `Vec<u8>` 属 Bytes 单值（`Wire::Bytes`），不在此列。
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
        if field.presence == Presence::Skipped || field.adapter_.decode_.is_some() {
            continue;
        }
        // 批次 1：`Vec<leaf>` / `Vec<Option<leaf>>`（元素是具体叶子子机）。
        // 批次 2：`Vec<User>` / `Vec<Option<User>>`（复用父 parser 的用户子机族）。
        // 批次 3：借用切片（leaf / user 元素，累积后 leak）。
        // 批次 4：内联嵌套序列 / map 内联序列（外层容器机递归组合内层容器机）。
        // 批次 5：自由 map（`MapLeaf` / `MapUser`）与 `Vec<map>`。
        let node = &field.node;
        let is_leaf = node.seq_leaf_parts_().is_some();
        let is_user = node.seq_user_parts_().is_some();
        let is_borrowed_leaf = node.slice_leaf_parts_().is_some();
        let is_borrowed_user = node.slice_user_parts_().is_some();
        let is_nested = node.seq_nested_parts_().is_some();
        let is_map_nested = node.map_nested_parts_().is_some();
        let is_map = node.map_leaf_parts_().is_some() || node.map_user_parts_().is_some();
        let is_vec_map = node.seq_map_parts_().is_some();
        // S4：序列元素是借用切片（`Vec<&'a [T]>` / `Vec<&'a [Inner]>`）。
        let is_seq_borrowed_slice = node
            .seq_parts_()
            .is_some_and(|(_, elem)| elem.slice_parts_().is_some());
        // S4：序列元素是其它容器（数组 / 单值包装 / owned 切片），由递归子机
        // 组合。`Box<[u8]>` 等 u8 owned 切片是 Bytes 单值特判，不参与嵌套容器
        // （schema 已拒绝该形态）。
        let is_seq_nested_container = node.seq_parts_().is_some_and(|(_, elem)| {
            elem.array_parts_().is_some()
                || elem.wrapper_parts_().is_some()
                || matches!(elem.owned_slice_leaf_parts_(), Some((_, kind)) if kind != LeafKind::Bytes)
        });
        // S4：map value 是其它容器（数组 / 包装 / owned 切片 / 自由 map）。
        let is_map_container_value =
            node.map_parts_().is_some() && !is_map && !is_map_nested && !is_vec_map;
        // 批次 6：定长数组 / owned 切片 / 单值包装。
        let is_array = node.array_parts_().is_some();
        let is_owned = node.owned_slice_user_parts_().is_some()
            || matches!(
                node.owned_slice_leaf_parts_(),
                Some((_, kind)) if kind != LeafKind::Bytes
            );
        // 字段位置 `Option<Box<T>>`（内部是 leaf 形态）的 null 由 token 层发
        // `Value { kind, ValueRef::Null }`，`or_null()` 不覆盖 `NeedValue`，因此
        // 该组合暂继续走旧扁平路径（值为 `Some` 时新旧 wire 一致）。
        let is_wrapped = node.wrapper_parts_().is_some()
            && !(field.presence == Presence::Optional
                && (node.wrapper_leaf_parts_().is_some()
                    || node.wrapper_borrowed_parts_().is_some()));
        if !is_leaf
            && !is_user
            && !is_borrowed_leaf
            && !is_borrowed_user
            && !is_nested
            && !is_map_nested
            && !is_map
            && !is_vec_map
            && !is_seq_borrowed_slice
            && !is_seq_nested_container
            && !is_map_container_value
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
            if field.node.map_user_parts_().is_some() {
                {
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
            } else {
                (None, None)
            }
        } else if is_array || is_owned || is_wrapped {
            // 批次 6：数组 / owned 切片的用户类型元素复用父 parser 既有子机泛型对
            // （数组 `__AUC{n}` / `__AUF{n}`、owned 切片 `__OUC{n}` / `__OUF{n}`）。
            if is_array && field.node.array_user_parts_().is_some() {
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
            } else if is_owned && field.node.owned_slice_user_parts_().is_some() {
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
            } else if is_wrapped && field.node.wrapper_user_parts_().is_some() {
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
        // S4：新放开的容器组合（如 `Vec<&'a [Inner]>` / `[&'a [Inner]; N]` /
        // `Box<&'a [Inner]>`）里的用户类型元素复用 `vec_children_` 收集到的
        // 泛型对与工厂槽；其余「含用户类型但接线不支持」的深层组合（如
        // `Vec<Vec<Vec<Inner>>>`）在宏期给出明确错误，而不是生成无法编译的机器。
        let (pair, factory_slot) = if pair.is_none() && node.contains_paired_user_() {
            let child = children
                .vec_children_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    let position = node
                        .first_user_position_description_()
                        .unwrap_or("未知位置");
                    Error::new_spanned(
                        &field.ty,
                        format!(
                            "denco derive 暂不支持该位置组合下的已派生用户类型元素（用户类型元素位于{position}；当前支持：Vec/序列容器元素、Vec<Vec<User>>、数组元素、owned 切片元素、借用切片元素、map value、Vec<map> value、Box<User>；更深的用户类型嵌套属后续阶段）"
                        ),
                    )
                })?;
            (
                Some((
                    child.generic_ident.clone(),
                    child.factory_generic_ident.clone(),
                )),
                Some(child.factory_slot.clone()),
            )
        } else {
            (pair, factory_slot)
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
pub(super) fn expand_struct_decode_(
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
    // 父上下文：仅在有解码适配器或泛型委托字段时持有；0 allocator + 委托
    // 走泛型 `__C`，其余情况用具体 `DecodeCtx<...>`。
    let needs_ctx = schema.needs_parent_ctx_();
    let parent_alloc = schema.parent_alloc_tokens_();
    let parent_ctx_ty = parent_ctx_ty_tokens_(schema);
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
    let borrowed_user_slices = struct_borrowed_user_slices_decode_(fields);
    let nested_children = struct_nested_children_decode_(fields);
    let map_nested_children = struct_map_nested_children_decode_(fields);
    let map_children = struct_map_children_decode_(fields);
    let vec_map_children = struct_vec_map_children_decode_(fields);
    for field in fields {
        // `&mut [T]` 没有 `Default` 值（`&[T]` / `&str` 有），因此
        // `#[denco(default)]` 对可变借用切片无法生成缺省值。
        if field.node.slice_parts_().is_some()
            && field.presence == Presence::Default
            && crate::schema_::borrowed_mutable_(&field.ty)
        {
            return Err(Error::new_spanned(
                &field.ty,
                "`&'a mut [T]` 字段不支持 #[denco(default)]（`&mut [T]` 没有 Default 值；请改为必填字段或 Option<&'a mut [T]>）",
            ));
        }
    }
    // `[Inner; N]`：固定 arity 的用户类型元素数组（每个位置一个子机）。
    let array_user_children: Vec<(usize, Ident, Type, usize)> = fields
        .iter()
        .filter_map(|field| {
            let len = field.node.array_user_parts_()?;
            let Type::Array(array) = crate::schema_::strip_option_ty_(&field.ty) else {
                return None;
            };
            let elem_ty = (*array.elem).clone();
            let slot = format_ident!("__array_user_{}_", field.index);
            Some((field.index, slot, elem_ty, len))
        })
        .collect();
    // owned 切片容器 + 用户类型元素：先累积到 `Vec<Inner, A>`，SeqEnd 转入容器。
    let owned_user_children: Vec<(usize, Ident, Type, AllocatorKind, Type, Type)> = fields
        .iter()
        .filter_map(|field| {
            field.node.owned_slice_user_parts_()?;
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
        })
        .collect();
    // 批次 1–6：`Vec<leaf>` / `Vec<User>` / 借用切片 / 内联嵌套序列 /
    // map 内联序列 / 自由 map / `Vec<map>` / 定长数组 / owned 切片 / 单值包装
    // 全部走可组合容器子机；未接入机器的字段仍走扁平内联 arm（S3 CP2 收尾）。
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
    // 子机（含委托 / 适配器）都作为入口实参构造并传入 `new_`；`__C0` 等子机
    // 泛型由实参类型推断，父上下文 `__ctx` 同时作为 `new_` 的首个实参持有。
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
    let delegate = delegate_decode_(schema)?;
    let (child_ctor_args_global, child_ctor_args_provider, child_ctor_args_ctx) =
        delegate_child_ctor_args_(&children, &alloc_ctx, &parent_alloc);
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
    // 自由 map 字段：key 槽（`Option<K>`）与用户类型 value 子机。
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
    let chain_ctor_args = |head: &[TokenStream2]| -> Vec<TokenStream2> {
        head.iter()
            .chain(vec_child_ctor_args.iter())
            .chain(array_user_child_ctor_args.iter())
            .chain(owned_user_child_ctor_args.iter())
            .chain(map_child_ctor_args.iter())
            .chain(nested_user_child_ctor_args.iter())
            .chain(map_nested_user_child_ctor_args.iter())
            .chain(vec_map_child_ctor_args.iter())
            .chain(borrowed_user_slice_ctor_args.iter())
            .cloned()
            .collect()
    };
    let all_child_ctor_args = ChildCtorArgs {
        global_: chain_ctor_args(&child_ctor_args_global),
        provider_: chain_ctor_args(&child_ctor_args_provider),
        ctx_: chain_ctor_args(&child_ctor_args_ctx),
    };
    let child_field_slots: Vec<(usize, Ident, bool)> = children
        .iter()
        .map(|child| (child.field_index, child.slot_ident.clone(), child.optional))
        .collect();
    let ctx_field_decl = if needs_ctx {
        quote! { ctx_: #parent_ctx_ty, }
    } else {
        quote! {}
    };
    let ctx_new_param = if needs_ctx {
        quote! { __ctx: #parent_ctx_ty, }
    } else {
        quote! {}
    };
    let ctx_field_init = if needs_ctx {
        quote! { ctx_: __ctx, }
    } else {
        quote! {}
    };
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
    let mut machine_predicates = schema.machine_where_predicates_();
    if let Some(delegate) = &delegate {
        machine_predicates.extend(delegate.base_bounds_.iter().cloned());
    }
    let machine_where = schema_::where_tokens_(&machine_predicates);
    let entry_where = schema_::where_tokens_(&schema.user_where_predicates_());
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
        delegate.as_ref(),
    );
    let tr_decode_impl = build_tr_decode_impl_(schema, delegate.as_ref());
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

    let struct_generic_params: Vec<TokenStream2> = decode_machine_params_with_ctx_(schema)
        .into_iter()
        .chain(all_generic_params.iter().cloned())
        .collect();
    let struct_generic_args: Vec<TokenStream2> = decode_machine_args_with_ctx_(schema)
        .into_iter()
        .chain(all_generic_idents.iter().map(|ident| quote! { #ident }))
        .collect();
    let MatchArms {
        name: match_name_arms,
        tag: match_tag_arms,
        index: match_index_arms,
    } = build_match_arms_(fields);
    let field_dispatch_arms =
        build_field_dispatch_arms_(fields, &state_ident, &child_field_slots, &seq_machines);
    let value_arms = build_value_arms_(fields, &slot_idents, &state_ident, &alloc_ctx);
    let seq_begin_arms = build_seq_begin_arms_(fields, &slot_idents, &state_ident);
    let seq_null_arms = build_seq_null_arms_(fields, &slot_idents, &state_ident);
    let seq_value_arms = build_seq_value_arms_(fields, &slot_idents, &alloc_ctx);
    let seq_end_arms = build_seq_end_arms_(fields, &state_ident);
    let seq_machine_null_arms =
        build_seq_machine_null_arms_(&seq_machines, &slot_idents, &state_ident);
    let seq_machine_event_arms =
        build_seq_machine_event_arms_(&seq_machines, &slot_idents, &state_ident);
    let owned_bytes_arms = build_owned_bytes_arms_(fields, &slot_idents, &state_ident);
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
            // 适配器字段与泛型委托字段缺失时：`#[denco(default)]`（Presence::Default）
            // 优先于 codec `initial_value`，再退到 `MissingField`。
            let missing_initial = field.adapter_.decode_.is_some() || field.node.is_delegate_();
            match field.presence {
                Presence::Required if missing_initial => {
                    let expr = missing_field_value_expr_(field, slot, &parent_alloc);
                    quote! { #field_ident: #expr, }
                }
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
                Presence::Optional if missing_initial => {
                    let expr = missing_field_value_expr_(field, slot, &parent_alloc);
                    quote! { #field_ident: #expr, }
                }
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
            OwnedBytes(usize),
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
        struct #decoder_ident<#(#struct_generic_params),*> #machine_where {
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            seen_: u64,
            last_index_: ::core::option::Option<usize>,
            output_: ::core::option::Option<#self_ty>,
            #ctx_field_decl
            #(#provider_field_decls)*
            #(#slot_decls)*
            #(#seq_machine_slot_decls)*
            #(#all_child_decls)*
        }

        impl<#(#struct_generic_params),*> #decoder_ident<#(#struct_generic_args),*>
        #machine_where
        {
            #[allow(clippy::too_many_arguments)]
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #(#all_child_params,)*
                #ctx_new_param
                #(#provider_new_params)*
            ) -> Self {
                #decoder_ident {
                    config_: config,
                    state_: #state_ident::Start,
                    seen_: 0u64,
                    last_index_: ::core::option::Option::None,
                    output_: ::core::option::Option::None,
                    #ctx_field_init
                    #(#slot_inits)*
                    #(#seq_machine_slot_inits)*
                    #(#all_child_inits)*
                    #(#provider_field_inits)*
                }
            }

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
                    (#state_ident::OwnedBytes(__index), TokenEvent::Value { kind, value }) => {
                        match __index {
                            #(#owned_bytes_arms)*
                            _ => ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            ),
                        }
                    }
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

        impl<#(#entry_impl_params),*> #self_ty
        #entry_where
        {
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

        #tr_decode_impl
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
    seq_machines: &[SeqMachineDec],
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        // 已接入容器子机的字段：先构造机器并返回其 `start()`；未接入的形态
        // （如字段位置 `Option<Box<leaf>>`）继续走下方旧扁平 arm。
        if let Some(machine) = seq_machines
            .iter()
            .find(|machine| machine.field_index_ == field_index)
        {
            arms.push(build_seq_machine_dispatch_arm_(machine, state_ident));
            continue;
        }
        // 带解码适配器的字段：不透明子机。`start()` 原样交给适配器；声明类型是
        // `Option<...>` 时用 `.or_null()` 允许 token 层探测显式 null 并发
        // `TokenEvent::Null`（原样转发给适配器，由适配器决定含义）。
        if field.adapter_.decode_.is_some() {
            let found = child_field_slots
                .iter()
                .find(|(field_index_of_child, _, _)| *field_index_of_child == field_index);
            let Some((_, child_slot, _)) = found else {
                arms.push(quote! {
                    #field_index => {
                        ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                    }
                });
                continue;
            };
            let start = if field.presence == Presence::Optional {
                quote! { __child.start().or_null() }
            } else {
                quote! { __child.start() }
            };
            arms.push(quote! {
                #field_index => {
                    self.state_ = #state_ident::Child(#field_index);
                    match self.#child_slot.as_ref() {
                        ::core::option::Option::Some(__child) => {
                            ::core::result::Result::Ok(#start)
                        }
                        ::core::option::Option::None => {
                            ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                        }
                    }
                }
            });
            continue;
        }
        let node = &field.node;
        let arm = if let Some(kind) = node.leaf_kind_() {
            let kind_tokens = kind.token_kind();
            quote! {
                #field_index => {
                    self.state_ = #state_ident::Value(#field_index);
                    ::core::result::Result::Ok(
                        DecodeAction::NeedValue { kind: #kind_tokens },
                    )
                }
            }
        } else if let Some(kind) = node.wrapper_leaf_parts_().map(|(_, kind)| kind) {
            let kind_tokens = kind.token_kind();
            quote! {
                #field_index => {
                    self.state_ = #state_ident::Value(#field_index);
                    ::core::result::Result::Ok(
                        DecodeAction::NeedValue { kind: #kind_tokens },
                    )
                }
            }
        } else if let Some((_, elem)) = node.wrapper_borrowed_parts_() {
            let kind_tokens = elem.leaf_kind_().token_kind();
            quote! {
                #field_index => {
                    self.state_ = #state_ident::Value(#field_index);
                    ::core::result::Result::Ok(
                        DecodeAction::NeedValue { kind: #kind_tokens },
                    )
                }
            }
        } else if node.seq_borrowed_parts_().is_some() {
            // 借用 leaf 序列（`Vec<&'a str>` 等）仍走旧扁平序列状态机。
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
        } else if let Some((_, kind)) = node.owned_slice_leaf_parts_() {
            // `Box<[u8]>` 等 owned 切片映射 Bytes 单值，仍走旧扁平路径。
            if kind == LeafKind::Bytes {
                quote! {
                    #field_index => {
                        self.state_ = #state_ident::OwnedBytes(#field_index);
                        ::core::result::Result::Ok(DecodeAction::NeedValue {
                            kind: ::abs_denco::message::TokenKind::Bytes,
                        })
                    }
                }
            } else {
                // 其它 owned 切片形态已由容器子机接管，不会走到这里。
                quote! {
                    #field_index => {
                        ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                    }
                }
            }
        } else if let Some(borrowed) = node.borrowed_leaf_() {
            let kind_tokens = borrowed.leaf_kind_().token_kind();
            quote! {
                #field_index => {
                    self.state_ = #state_ident::Value(#field_index);
                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                        kind: #kind_tokens,
                    })
                }
            }
        } else if node.owned_bytes_() {
            quote! {
                #field_index => {
                    self.state_ = #state_ident::Value(#field_index);
                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                        kind: ::abs_denco::message::TokenKind::Bytes,
                    })
                }
            }
        } else if node.is_user_() || node.is_delegate_() || node.wrapper_user_parts_().is_some() {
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
        } else {
            // 其余容器形态（批次 1–6）已由容器子机接管，不会走到这里。
            quote! {
                #field_index => {
                    ::core::result::Result::Err(TrMessageError::UnexpectedToken)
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
    let borrowed = field
        .node
        .borrowed_leaf_()
        .expect("build_borrowed_leaf_store_ 只处理借用 leaf（str / bytes）");
    let (variant, value_expr) = match borrowed {
        crate::schema_::BorrowedLeaf::Str => (
            quote! { ::abs_denco::message::ValueRef::String },
            quote! { ::abs_denco::message::copy_str_in(__payload, #alloc_expr) },
        ),
        crate::schema_::BorrowedLeaf::Bytes { mutable: true } => (
            quote! { ::abs_denco::message::ValueRef::Bytes },
            quote! {
                ::abs_denco::message::copy_slice_mut_in::<u8, _>(__payload, #alloc_expr)
            },
        ),
        crate::schema_::BorrowedLeaf::Bytes { mutable: false } => (
            quote! { ::abs_denco::message::ValueRef::Bytes },
            quote! { ::abs_denco::message::copy_bytes_in(__payload, #alloc_expr) },
        ),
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

/// 字段的 leaf 形态：`(leaf kind, 包装容器)`；非 leaf 字段返回 `None`。
///
/// 覆盖 owned Bytes（`Vec<u8>`）、普通 leaf 与单值包装内部 leaf 三种旧扁平
/// `Value` 路径；其余形态由容器子机 / 借用路径接管。
fn existing_leaf_parts_(
    field: &FieldSchema,
) -> Option<(LeafKind, Option<crate::schema_::WrapperKind>)> {
    if field.node.owned_bytes_() {
        return Some((LeafKind::Bytes, None));
    }
    if let Some(kind) = field.node.leaf_kind_() {
        return Some((kind, None));
    }
    if let Some((container, kind)) = field.node.wrapper_leaf_parts_() {
        return Some((kind, Some(container)));
    }
    None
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
        if field.presence == Presence::Skipped || field.adapter_.decode_.is_some() {
            continue;
        }
        let field_index = field.index;
        if field.node.borrowed_leaf_().is_some() {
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
        if let Some((container, elem)) = field.node.wrapper_borrowed_parts_() {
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
        let Some((kind, wrapper)) = existing_leaf_parts_(field) else {
            continue;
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
        if field.adapter_.decode_.is_some() {
            continue;
        }
        // 未接入容器子机的序列形态只剩「元素是借用 leaf」的旧路径。
        let Some((container, elem, elem_optional)) = field.node.seq_borrowed_parts_() else {
            continue;
        };
        let kind_tokens = elem.leaf_kind_().token_kind();
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let optional = field.presence == Presence::Optional;
        let hasher = match &field.node.wire_ {
            crate::wire_::Wire::Set { hasher, .. } => hasher.clone(),
            _ => None,
        };
        let new_expr = container.new_expr_(&field.allocator, hasher.as_ref());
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
        if field.presence != Presence::Optional || field.adapter_.decode_.is_some() {
            continue;
        }
        if field.node.seq_borrowed_parts_().is_none() {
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
        if field.adapter_.decode_.is_some() {
            continue;
        }
        // 未接入容器子机的序列形态只剩「元素是借用 leaf」的旧路径。
        let Some((container, borrowed, elem_optional)) = field.node.seq_borrowed_parts_() else {
            continue;
        };
        let kind = borrowed.leaf_kind_();
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let kind_tokens = kind.token_kind();
        let optional = field.presence == Presence::Optional;
        let variant = kind.value_variant();
        let value_expr = borrowed_leaf_value_expr_(borrowed, quote! { __payload }, alloc_ctx).1;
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
            || field.adapter_.decode_.is_some()
            || field.node.seq_borrowed_parts_().is_none()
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
    /// 是否为泛型委托（`Wire::Delegate`）；此时 `user_ty` 是类型参数 `B`。
    delegate: bool,
    /// 解码适配器类型（`as` / `decode_as`）；`Some` 表示不透明适配器子机。
    adapter_: Option<Type>,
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
    /// 递归 wire 树（S3 起是唯一 schema 表示）。
    node: &'a crate::wire_::Node,
    /// struct variant 字段是 `Option<...>`（newtype/tuple payload 元素不允许
    /// `Option`，见 `enum_schema_` 的校验）。
    optional: bool,
    /// payload 元素的适配器属性（`as` / `encode_as` / `decode_as`）。
    adapter_: &'a schema_::AdapterAttrs,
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
                node: &element.node,
                optional: false,
                adapter_: &element.adapter_,
            }),
            VariantShape::Tuple(elements) => {
                for (element_index, element) in elements.iter().enumerate() {
                    sites.push(EnumPayloadSite {
                        context: EnumChildContext::Tuple(variant_index, element_index),
                        ty: &element.ty,
                        node: &element.node,
                        optional: false,
                        adapter_: &element.adapter_,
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
                        node: &field.node,
                        optional: field.presence == Presence::Optional,
                        adapter_: &field.adapter_,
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
        && (field.node.map_leaf_parts_().is_some() || field.node.map_user_parts_().is_some())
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
    // 带解码适配器的 payload 是不透明子机，不展开 wire，也不走容器子机。
    if site.adapter_.decode_.is_some() {
        return false;
    }
    let node = site.node;
    if node.seq_parts_().is_some()
        || node.map_parts_().is_some()
        || node.slice_parts_().is_some()
        || node.array_parts_().is_some()
        || node.owned_slice_user_parts_().is_some()
    {
        return true;
    }
    if matches!(
        node.owned_slice_leaf_parts_(),
        Some((_, kind)) if kind != LeafKind::Bytes
    ) {
        return true;
    }
    if node.wrapper_user_parts_().is_some() {
        return true;
    }
    if node.wrapper_leaf_parts_().is_some() {
        // 字段位置 `Option<Box<T>>`（内部 leaf 形态）的 null 由 token 层发
        // `Value { kind, ValueRef::Null }`，`or_null()` 不覆盖 `NeedValue`，
        // 该组合继续走旧扁平路径（与 struct 字段一致）。
        return !site.optional;
    }
    false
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
        let pair: Option<(Ident, Ident)> = if site.node.wrapper_user_parts_().is_some() {
            {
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
        } else if site.node.seq_user_parts_().is_some()
            || site.node.slice_user_parts_().is_some()
            || site.node.array_user_parts_().is_some()
            || site.node.owned_slice_user_parts_().is_some()
            || site.node.map_user_parts_().is_some()
        {
            {
                let user_ty = if site.node.map_user_parts_().is_some() {
                    map_value_user_ty_(site.ty)
                } else {
                    crate::schema_::seq_user_elem_ty_(site.ty)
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
        } else {
            None
        };
        // 含用户类型但现有 payload 接线不支持的组合（如 payload
        // `Vec<&'a [Inner]>` / 深层用户嵌套）：宏期给出明确错误，避免生成无法
        // 编译的机器。
        if pair.is_none() && site.node.contains_paired_user_() {
            let position = site
                .node
                .first_user_position_description_()
                .unwrap_or("未知位置");
            return Err(Error::new_spanned(
                site.ty,
                format!(
                    "denco derive 暂不支持该位置组合下的已派生用户类型 enum payload（用户类型元素位于{position}；当前支持：Vec/序列容器元素、数组元素、owned 切片元素、借用切片元素、map value、Box<User>；更深的用户类型嵌套属后续阶段）"
                ),
            ));
        }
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
                && (site.node.map_leaf_parts_().is_some() || site.node.map_user_parts_().is_some()),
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
/// batch 7 起用户元素数组 / owned 切片改由容器子机接管，不再在这里收集，也不再
/// 在收集阶段报宏期错误；其余形态的门禁保持不变。
fn enum_children_decode_(enum_schema: &EnumSchema) -> Result<Vec<EnumChildDec>> {
    let mut children: Vec<EnumChildDec> = Vec::new();
    for site in enum_payload_sites_(enum_schema) {
        if let Some(adapter) = &site.adapter_.decode_ {
            let ordinal = children.len();
            children.push(EnumChildDec {
                context: site.context,
                slot_ident: format_ident!("__child_{}_", ordinal),
                generic_ident: format_ident!("__C{}", ordinal),
                user_ty: site.ty.clone(),
                delegate: false,
                adapter_: Some(adapter.clone()),
            });
            continue;
        }
        if site.node.is_delegate_() {
            let ordinal = children.len();
            children.push(EnumChildDec {
                context: site.context,
                slot_ident: format_ident!("__child_{}_", ordinal),
                generic_ident: format_ident!("__C{}", ordinal),
                user_ty: site.ty.clone(),
                delegate: true,
                adapter_: None,
            });
            continue;
        }
        let user_ty = if site.node.is_user_() {
            schema_::inner_user_ty_(site.ty)
        } else if site.node.wrapper_user_parts_().is_some() {
            crate::schema_::wrapper_inner_ty_(site.ty)
        } else if site.node.array_user_parts_().is_some()
            || site.node.owned_slice_user_parts_().is_some()
        {
            // batch 7：用户元素数组 / owned 切片改由容器子机接管。
            continue;
        } else if site.node.seq_nested_parts_().is_some()
            || site.node.map_nested_parts_().is_some()
            || site.node.seq_map_parts_().is_some()
            || site.node.seq_borrowed_parts_().is_some()
            || site.node.array_borrowed_parts_().is_some()
            || site.node.wrapper_borrowed_parts_().is_some()
        {
            return Err(Error::new_spanned(
                site.ty,
                "denco derive 暂不支持 enum payload 的嵌套序列 / map 序列容器（当前 payload 容器支持 Vec/序列容器、自由 map、Box/Rc/Arc 包装、定长数组 / owned 切片与借用切片）",
            ));
        } else {
            continue;
        };
        let ordinal = children.len();
        children.push(EnumChildDec {
            context: site.context,
            slot_ident: format_ident!("__child_{}_", ordinal),
            generic_ident: format_ident!("__C{}", ordinal),
            user_ty,
            delegate: false,
            adapter_: None,
        });
    }
    Ok(children)
}

/// 生成 enum `children` 组在三条入口路径下的构造实参。
fn enum_child_ctor_args_(
    children: &[EnumChildDec],
    alloc_ctx: &AllocContext,
    parent_alloc: &TokenStream2,
) -> (Vec<TokenStream2>, Vec<TokenStream2>, Vec<TokenStream2>) {
    let mut global = Vec::with_capacity(children.len());
    let mut provider = Vec::with_capacity(children.len());
    let mut ctx = Vec::with_capacity(children.len());
    for child in children {
        let expr = if let Some(adapter) = &child.adapter_ {
            adapter_decode_ctor_expr_(adapter, &child.user_ty, parent_alloc)
        } else if child.delegate {
            delegate_decode_ctor_expr_(&child.user_ty)
        } else {
            child_ctor_expr_(&child.user_ty, alloc_ctx)
        };
        global.push(expr.clone());
        provider.push(expr.clone());
        ctx.push(expr);
    }
    (global, provider, ctx)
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
    // 父上下文：仅在有解码适配器或泛型委托 payload 时持有。
    let needs_ctx = schema.needs_parent_ctx_();
    let parent_alloc = schema.parent_alloc_tokens_();
    let parent_ctx_ty = parent_ctx_ty_tokens_(schema);
    let variant_name_fn_ident = format_ident!("__denco_decode_match_variant_{}", ident);
    let variants = &enum_schema.variants;
    let children = enum_children_decode_(enum_schema)?;
    let payload_machines =
        enum_payload_machines_decode_(enum_schema, &children, &alloc_ctx, schema)?;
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
    let delegate = delegate_decode_(schema)?;
    let (child_ctor_args_global, child_ctor_args_provider, child_ctor_args_ctx) =
        enum_child_ctor_args_(&children, &alloc_ctx, &parent_alloc);
    let child_slot_for = |context: EnumChildContext| -> Ident {
        children
            .iter()
            .find(|child| child.context == context)
            .map(|child| child.slot_ident.clone())
            .expect("嵌套子槽必须存在")
    };

    let all_generic_params: Vec<TokenStream2> = generic_params
        .iter()
        .cloned()
        .chain(payload_machine_generic_params.iter().cloned())
        .collect();
    // 泛型实参顺序必须与 `all_generic_params` 完全一致：先是各自全部子机泛型，
    // 再是全部工厂泛型（交错会导致 impl 泛型实参错位）。
    let mut all_generic_idents: Vec<Ident> = generic_idents
        .iter()
        .map(|ident| (*ident).clone())
        .collect();
    all_generic_idents.extend(payload_machine_generic_idents.iter().cloned());
    let all_child_params: Vec<TokenStream2> = child_params
        .iter()
        .cloned()
        .chain(payload_machine_factory_params.iter().cloned())
        .collect();
    let all_child_decls: Vec<TokenStream2> = child_decls
        .iter()
        .cloned()
        .chain(payload_machine_slot_decls.iter().cloned())
        .chain(payload_machine_factory_decls.iter().cloned())
        .collect();
    let all_child_inits: Vec<TokenStream2> = child_inits
        .iter()
        .cloned()
        .chain(payload_machine_slot_inits.iter().cloned())
        .chain(payload_machine_factory_inits.iter().cloned())
        .collect();
    let chain_ctor_args = |head: &[TokenStream2]| -> Vec<TokenStream2> {
        head.iter()
            .chain(payload_machine_factory_ctor_args.iter())
            .cloned()
            .collect()
    };
    let all_child_ctor_args = ChildCtorArgs {
        global_: chain_ctor_args(&child_ctor_args_global),
        provider_: chain_ctor_args(&child_ctor_args_provider),
        ctx_: chain_ctor_args(&child_ctor_args_ctx),
    };
    let ctx_field_decl = if needs_ctx {
        quote! { ctx_: #parent_ctx_ty, }
    } else {
        quote! {}
    };
    let ctx_new_param = if needs_ctx {
        quote! { __ctx: #parent_ctx_ty, }
    } else {
        quote! {}
    };
    let ctx_field_init = if needs_ctx {
        quote! { ctx_: __ctx, }
    } else {
        quote! {}
    };
    let mut slot_decls: Vec<TokenStream2> = Vec::new();
    let mut slot_inits: Vec<TokenStream2> = Vec::new();
    let mut variant_name_checks: Vec<TokenStream2> = Vec::new();
    let mut variant_tag_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_value_arms: Vec<TokenStream2> = Vec::new();
    let mut tuple_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut tuple_value_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_field_fns: Vec<TokenStream2> = Vec::new();
    let mut struct_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_field_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_value_arms: Vec<TokenStream2> = Vec::new();
    let mut struct_end_arms: Vec<TokenStream2> = Vec::new();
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
                // 解码适配器 payload：不透明子机，`start()` / 事件原样转发，Done 后
                // `finish` 构造 variant。`Option<...>` payload 用 `.or_null()` 让 token
                // 层可探测显式 null 并发 `TokenEvent::Null`（由适配器决定含义）。
                if element.adapter_.decode_.is_some() {
                    let context = EnumChildContext::Newtype(variant_index);
                    let child_slot = child_slot_for(context);
                    let start = if schema_::is_option_ty_(element_ty) {
                        quote! { __child.start().or_null() }
                    } else {
                        quote! { __child.start() }
                    };
                    payload_begin_arms.push(quote! {
                        #variant_index => {
                            self.state_ = #state_ident::ChildNewtype(#variant_index);
                            match self.#child_slot.as_ref() {
                                ::core::option::Option::Some(__child) => {
                                    ::core::result::Result::Ok(#start)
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
                                    #ident::#variant_ident(__output),
                                );
                                self.state_ = #state_ident::UnionEnd;
                                ::core::result::Result::Ok(DecodeAction::NeedEnumEnd)
                            } else {
                                ::core::result::Result::Ok(__action)
                            }
                        }
                    });
                    continue;
                }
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
                let payload_node = &element.node;
                if let Some(elem) = payload_node.borrowed_leaf_() {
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
                } else if payload_node.seq_borrowed_parts_().is_some()
                    || payload_node.array_borrowed_parts_().is_some()
                    || payload_node.wrapper_borrowed_parts_().is_some()
                {
                    return Err(Error::new_spanned(
                        element_ty,
                        "denco derive 暂不支持 enum payload 的借用容器（`Vec<&'a str>` 等 payload 留后续阶段；`&'a str` / `&'a [u8]` payload 已支持）",
                    ));
                } else if let Some(kind) = payload_node.leaf_kind_() {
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
                } else if payload_node.owned_bytes_() {
                    let kind = LeafKind::Bytes;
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
                } else if let Some((_, kind)) = payload_node.owned_slice_leaf_parts_() {
                    if kind != LeafKind::Bytes {
                        return Err(Error::new_spanned(
                            element_ty,
                            "内部错误：非 Bytes 的 owned 切片 payload 应由容器子机接管",
                        ));
                    }
                    let alloc_ty = element.allocator.type_tokens_();
                    let alloc_expr_self = element.allocator.alloc_value_self_();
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
                } else if payload_node.seq_nested_parts_().is_some()
                    || payload_node.map_nested_parts_().is_some()
                    || payload_node.seq_map_parts_().is_some()
                {
                    return Err(Error::new_spanned(
                        element_ty,
                        "denco derive 暂不支持 enum payload 为固定数组（用户类型元素）/owned 切片（用户类型元素）/借用容器/嵌套序列/map 序列（当前 payload 支持 Vec/序列容器、自由 map、Box/Rc/Arc 包装、借用 leaf/借用切片与 leaf 元素数组/owned 切片）",
                    ));
                } else if payload_node.is_user_() || payload_node.is_delegate_() {
                    let context = EnumChildContext::Newtype(variant_index);
                    let child_slot = child_slot_for(context);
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
                                    #ident::#variant_ident(__output),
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
                    // 解码适配器 payload 元素：不透明子机。
                    if element.adapter_.decode_.is_some() {
                        let child_slot = child_slot_for(context);
                        let start = if schema_::is_option_ty_(&element.ty) {
                            quote! { __child.start().or_null() }
                        } else {
                            quote! { __child.start() }
                        };
                        return quote! {
                            self.state_ = #state_ident::ChildTuple(#variant_index, #element_index);
                            return match self.#child_slot.as_ref() {
                                ::core::option::Option::Some(__child) => {
                                    ::core::result::Result::Ok(#start)
                                }
                                ::core::option::Option::None => {
                                    ::core::result::Result::Err(
                                        TrMessageError::UnexpectedToken,
                                    )
                                }
                            };
                        };
                    }
                    if let Some(machine) = enum_payload_machine_for_(&payload_machines, context) {
                        return build_enum_payload_machine_start_block_(machine, &state_ident);
                    }
                    let node = &element.node;
                    if let Some(kind) = node
                        .leaf_kind_()
                        .or_else(|| node.wrapper_leaf_parts_().map(|(_, kind)| kind))
                        .or_else(|| node.owned_bytes_().then_some(LeafKind::Bytes))
                    {
                        let kind_tokens = kind.token_kind();
                        quote! {
                            self.state_ = #state_ident::TupleValue(#variant_index, #element_index);
                            return ::core::result::Result::Ok(DecodeAction::NeedValue {
                                kind: #kind_tokens,
                            });
                        }
                    } else if let Some(elem) = node.borrowed_leaf_() {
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
                    } else if node.is_user_()
                        || node.is_delegate_()
                        || node.wrapper_user_parts_().is_some()
                    {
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
                    } else {
                        quote! {
                            ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                        }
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
                    let node = &element.node;
                    if let Some(elem) = node.borrowed_leaf_() {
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
                    } else if node.seq_borrowed_parts_().is_some()
                        || node.array_borrowed_parts_().is_some()
                        || node.wrapper_borrowed_parts_().is_some()
                    {
                        return Err(Error::new_spanned(
                            &element.ty,
                            "denco derive 暂不支持 enum payload 的借用容器（`Vec<&'a str>` 等 payload 留后续阶段；`&'a str` / `&'a [u8]` payload 已支持）",
                        ));
                    } else if let Some(kind) = node.leaf_kind_() {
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
                    } else if node.owned_bytes_() {
                        let kind = LeafKind::Bytes;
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
                    } else if node.is_user_()
                        || node.is_delegate_()
                        || node.wrapper_user_parts_().is_some()
                    {
                        let context = EnumChildContext::Tuple(variant_index, element_index);
                        let child_slot = child_slot_for(context);
                        let slot =
                            format_ident!("__slot_tuple_{}_{}_", variant_index, element_index);
                        let wrap_output = quote! { __output };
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
                    // 解码适配器字段：不透明子机。声明类型为 Option 时用 `.or_null()`
                    // 允许 token 层探测显式 null，并走 `ChildStruct`（不拦截 null、
                    // 原样转发给适配器）。
                    if field.adapter_.decode_.is_some() {
                        let context = EnumChildContext::StructField(variant_index, field_index);
                        let child_slot = child_slot_for(context);
                        let start = if field.presence == Presence::Optional {
                            quote! { __child.start().or_null() }
                        } else {
                            quote! { __child.start() }
                        };
                        field_dispatch.push(quote! {
                            #field_index => {
                                self.state_ = #state_ident::ChildStruct(
                                    #variant_index,
                                    #field_index,
                                );
                                match self.#child_slot.as_ref() {
                                    ::core::option::Option::Some(__child) => {
                                        ::core::result::Result::Ok(#start)
                                    }
                                    ::core::option::Option::None => {
                                        ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        )
                                    }
                                }
                            }
                        });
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
                                    self.#slot = ::core::option::Option::Some(__output);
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
                        continue;
                    }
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
                    let node = &field.node;
                    if let Some(elem) = node.borrowed_leaf_() {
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
                    } else if node.seq_borrowed_parts_().is_some()
                        || node.array_borrowed_parts_().is_some()
                        || node.wrapper_borrowed_parts_().is_some()
                    {
                        return Err(Error::new_spanned(
                            &field.ty,
                            "denco derive 暂不支持 enum struct variant 字段的借用容器（`Vec<&'a str>` 等字段留后续阶段；`&'a [T]` 借用切片已支持）",
                        ));
                    } else if let Some(kind) = node.leaf_kind_() {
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
                    } else if node.owned_bytes_() {
                        let kind = LeafKind::Bytes;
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
                    } else if node.owned_slice_leaf_parts_().is_some()
                        || node.seq_nested_parts_().is_some()
                        || node.map_nested_parts_().is_some()
                        || node.seq_map_parts_().is_some()
                    {
                        return Err(Error::new_spanned(
                            &field.ty,
                            "denco derive 暂不支持 struct variant 字段为固定数组/owned 切片/借用容器/嵌套序列/map 序列（当前 payload 支持 Vec/序列容器、自由 map、Box/Rc/Arc 包装与借用 leaf/借用切片）",
                        ));
                    } else if node.is_user_()
                        || node.is_delegate_()
                        || node.wrapper_user_parts_().is_some()
                    {
                        let context = EnumChildContext::StructField(variant_index, field_index);
                        let child_slot = child_slot_for(context);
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
                                            ::core::option::Option::Some(__output),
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
                                            ::core::option::Option::Some(__output);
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
                    } else {
                        // 其余容器形态（batch 7）已由 payload 子机接管。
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
                        let missing_initial =
                            field.adapter_.decode_.is_some() || field.node.is_delegate_();
                        match field.presence {
                            Presence::Required if missing_initial => {
                                let expr = missing_field_value_expr_(field, &slot, &parent_alloc);
                                quote! { #field_ident: #expr, }
                            }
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
                            Presence::Optional if missing_initial => {
                                let expr = missing_field_value_expr_(field, &slot, &parent_alloc);
                                quote! { #field_ident: #expr, }
                            }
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

    let enum_generic_params: Vec<TokenStream2> = decode_machine_params_with_ctx_(schema)
        .into_iter()
        .chain(all_generic_params.iter().cloned())
        .collect();
    let enum_generic_args: Vec<TokenStream2> = decode_machine_args_with_ctx_(schema)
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
    let mut machine_predicates = schema.machine_where_predicates_();
    if let Some(delegate) = &delegate {
        machine_predicates.extend(delegate.base_bounds_.iter().cloned());
    }
    let machine_where = schema_::where_tokens_(&machine_predicates);
    let entry_where = schema_::where_tokens_(&schema.user_where_predicates_());
    let old_entry_doc = old_entry_doc_tokens_(schema);
    // batch 7：payload 借用切片（用户类型元素 `&'l [Inner]`）的容器子机 impl 带
    // `元素类型: 'l` 谓词（`Box::leak` 要求）；父机 trait impl 需同步该约束。
    let payload_borrowed_bounds: Vec<TokenStream2> = enum_payload_sites_(enum_schema)
        .iter()
        .filter(|site| site.node.slice_user_parts_().is_some())
        .filter_map(|site| {
            let (lifetime, _) = crate::schema_::borrowed_slice_ty_parts_(site.ty)?;
            let elem_ty = crate::schema_::borrowed_slice_elem_ty_(site.ty);
            Some(quote! { #elem_ty: #lifetime })
        })
        .collect();
    let entry_tokens = build_decode_entry_tokens_(
        schema,
        &decoder_ident,
        &all_child_ctor_args,
        &payload_borrowed_bounds,
        delegate.as_ref(),
    );
    let tr_decode_impl = build_tr_decode_impl_(schema, delegate.as_ref());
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
        struct #decoder_ident<#(#enum_generic_params),*> #machine_where {
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            seen_: u64,
            last_index_: ::core::option::Option<usize>,
            output_: ::core::option::Option<#self_ty>,
            #ctx_field_decl
            #(#provider_field_decls)*
            #(#slot_decls)*
            #(#all_child_decls)*
        }

        impl<#(#enum_generic_params),*> #decoder_ident<#(#enum_generic_args),*>
        #machine_where
        {
            #[allow(clippy::too_many_arguments)]
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #(#all_child_params,)*
                #ctx_new_param
                #(#provider_new_params)*
            ) -> Self {
                #decoder_ident {
                    config_: config,
                    state_: #state_ident::Start,
                    seen_: 0u64,
                    last_index_: ::core::option::Option::None,
                    output_: ::core::option::Option::None,
                    #ctx_field_init
                    #(#slot_inits)*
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

        impl<#(#entry_impl_params),*> #self_ty
        #entry_where
        {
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

        #tr_decode_impl

        #(#struct_field_fns)*
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// enum payload 容器（序列容器 / 自由 map / 包装容器）的辅助生成
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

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

/// 生成 owned 切片容器（`Box<[u8]>` 等映射 Bytes 单值）的旧扁平解码分支。
///
/// 非 Bytes 元素的 owned 切片（`Box<[T], A>` 等）已由容器子机接管。
fn build_owned_bytes_arms_(
    fields: &[FieldSchema],
    slot_idents: &[Ident],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for (field, slot) in fields.iter().zip(slot_idents) {
        if field.presence == Presence::Skipped || field.adapter_.decode_.is_some() {
            continue;
        }
        if !matches!(
            field.node.owned_slice_leaf_parts_(),
            Some((_, LeafKind::Bytes))
        ) {
            continue;
        }
        let field_index = field.index;
        let field_ty = crate::schema_::strip_option_ty_(&field.ty);
        let alloc_ty = field.allocator.type_tokens_();
        let alloc_value = field.allocator.alloc_value_self_();
        let present = optional_container_wrap_(fields, field_index, quote! { __out });
        let store = if field.presence == Presence::Optional {
            quote! {
                match value {
                    ::abs_denco::message::ValueRef::Null => {
                        self.#slot = ::core::option::Option::Some(
                            ::core::option::Option::None,
                        );
                    }
                    ::abs_denco::message::ValueRef::Bytes(__payload) => {
                        let mut __vec: ::abs_denco::allocator::Vec<u8, #alloc_ty> =
                            ::abs_denco::allocator::Vec::new_in(#alloc_value);
                        __vec.extend_from_slice(__payload);
                        let __out: #field_ty = __vec.into();
                        self.#slot = ::core::option::Option::Some(#present);
                    }
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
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
                let mut __vec: ::abs_denco::allocator::Vec<u8, #alloc_ty> =
                    ::abs_denco::allocator::Vec::new_in(#alloc_value);
                __vec.extend_from_slice(__payload);
                let __out: #field_ty = __vec.into();
                self.#slot = ::core::option::Option::Some(__out);
            }
        };
        arms.push(quote! {
            #field_index => {
                #store
                self.state_ = #state_ident::Fields;
                ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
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
        && (field.node.map_leaf_parts_().is_some()
            || field.node.map_user_parts_().is_some()
            || field.node.map_nested_parts_().is_some())
}
