//! tuple struct（`struct Pair(T0, T1, ...)`）的 derive 生成。
//!
//! # wire 语义
//!
//! tuple struct 按声明顺序编码为**字段序列**（JSON 数组 / MessagePack 数组）：
//!
//! - 每个非跳过字段占一个位置；`skip` / `PhantomData` 字段不上 wire，解码时填
//!   `Default::default()`；
//! - `Option<T>` 字段始终占位：`None` 写显式 null（不随 `OptionRepr::Absent`
//!   省略，否则后续位置错位）；缺失字段位置由 token 层按位置错误处理；
//! - 字段级适配器（`as` / `encode_as` / `decode_as`）与普通字段类型复用具名
//!   struct 的字段级生成能力；字段上不支持 `rename` / `alias` / `tag` /
//!   `#[denco(default)]`（没有 key 与缺省语义，可选性请用 `Option<T>`）。
//!
//! # 实现方式（零语义差异复用）
//!
//! - **解码**：为 tuple struct 生成一个私有的**具名字段影子结构体**
//!   （`__DencoTupleShadow{Type}`，字段 `__f0` / `__f1`…，类型与适配器属性完全
//!   照搬），复用 [`crate::decode_::expand_struct_decode_`] 生成影子 parser；外层
//!   再包一层极薄的 `TrMessageDecoder`，把 wire 上的字段序列翻译成影子 parser 的
//!   `StructBegin` / `FieldKey::Index(i)` / 值事件 / `StructEnd`，最后把影子输出
//!   映射回 tuple struct。影子 parser 的 key 匹配、容器子机、借用、适配器、
//!   泛型委托等全部由既有具名 struct 代码承担。
//! - **编码**：复用 [`crate::encode_::expand_struct_encode_`] 的 generator
//!   （字段访问走元组下标），外层包一层动作翻译器：`WriteStructBegin` →
//!   `WriteSeqBegin`、`WriteField*` → `WriteValue`（丢弃字段 key / FieldBegin /
//!   FieldEnd）、`WriteStructEnd` → `WriteSeqEnd`；`ack` 反向映射回内层协议。
//!
//! 外层入口（`denco_decoder` / `denco_decoder_in` / `__denco_decoder_in_` /
//! `denco_decoder_ctx_`）复用内层影子 parser / 具名 struct generator 的既有入口，
//! 保持与具名 struct 完全一致的能力边界（0/1/≥2 allocator、泛型委托、借用输出
//! 等）。

use zyn::{
    proc_macro2::{Ident, TokenStream as TokenStream2, TokenTree},
    quote::{format_ident, quote},
    syn::{Error, Result},
};

use crate::schema_::{self, FieldSchema, LeafKind, Presence, StructSchema, TypeSchema};

/// 过滤掉含 `Self` 的 `where` 谓词（影子结构体不是用户类型本身）。
fn filter_non_self_predicates_(predicates: Vec<TokenStream2>) -> Vec<TokenStream2> {
    predicates
        .into_iter()
        .filter(|predicate| !contains_self_(predicate))
        .collect()
}

/// 递归判断 token 流里是否出现 `Self` 标识符。
fn contains_self_(tokens: &TokenStream2) -> bool {
    for tree in tokens.clone() {
        match tree {
            TokenTree::Ident(ident) if ident == "Self" => return true,
            TokenTree::Group(group) if contains_self_(&group.stream()) => return true,
            _ => {}
        }
    }
    false
}

/// tuple struct 的某个字段是否走「单值叶子」解码路径，以及它在 wire 上要求的 kind。
///
/// 只有这类 `Option<T>` 字段会在影子 parser 里发出 `NeedValue { kind }`；容器型
/// 可选字段已由影子 parser 的 `.or_null()` 处理显式 null。判断顺序与
/// `decode_::build_field_dispatch_arms_` 的单值叶子路径一致。
fn optional_leaf_kind_(field: &FieldSchema) -> Option<LeafKind> {
    let node = &field.node;
    if let Some(kind) = node.leaf_kind_() {
        return Some(kind);
    }
    if let Some((_, kind)) = node.wrapper_leaf_parts_() {
        return Some(kind);
    }
    if let Some((_, elem)) = node.wrapper_borrowed_parts_() {
        return Some(elem.leaf_kind_());
    }
    if let Some((_, kind)) = node.owned_slice_leaf_parts_() {
        return Some(kind);
    }
    if let Some(borrowed) = node.borrowed_leaf_() {
        return Some(borrowed.leaf_kind_());
    }
    if node.owned_bytes_() {
        return Some(LeafKind::Bytes);
    }
    None
}

/// tuple struct 解码侧生成（影子具名 struct parser + 序列翻译包裹器）。
pub(crate) fn expand_tuple_struct_decode_(
    schema: &TypeSchema,
    struct_schema: &StructSchema,
) -> Result<TokenStream2> {
    let ident = &schema.ident;
    let self_ty = schema.self_ty_tokens_();
    let shadow_ident = format_ident!("__DencoTupleShadow{}", ident);
    let wrapper_ident = format_ident!("__DencoTupleDecode{}", ident);
    let state_ident = format_ident!("__DencoTupleDecode{}State", ident);
    let tag_width = schema.tag_width.tokens();
    let fields = &struct_schema.fields;
    let user_generic_args = schema.generic_args_();

    // ---- 影子具名 struct 定义 ----
    // 影子保留原 tuple struct 的**全部**字段（含 skip / PhantomData）：这样泛型 /
    // 生命周期 / const 参数仍被字段类型使用（否则生成物 E0392），字段下标也与原
    // schema 一一对应。
    let mut wire_fields: Vec<&FieldSchema> = Vec::new();
    // 影子的字段定义分两份：解析用的一份带 `#[denco(...)]`（helper 属性只在
    // derive 输入上被识别），真正生成的 struct 定义不能再带 `#[denco]` 属性
    // （否则编译器报 "cannot find attribute `denco`"）。
    let mut shadow_field_defs_parse: Vec<TokenStream2> = Vec::new();
    let mut shadow_field_defs_emit: Vec<TokenStream2> = Vec::new();
    for field in fields {
        let f_ident = format_ident!("__f{}", field.index);
        let ty = &field.ty;
        let mut attrs: Vec<TokenStream2> = Vec::new();
        if field.presence == Presence::Skipped {
            attrs.push(quote! { #[denco(skip)] });
        } else if let Some(adapter) = &field.adapter_.decode_ {
            attrs.push(quote! { #[denco(decode_as = #adapter)] });
        }
        shadow_field_defs_parse.push(quote! { #(#attrs)* #f_ident: #ty, });
        shadow_field_defs_emit.push(quote! { #f_ident: #ty, });
        if field.presence != Presence::Skipped {
            wire_fields.push(field);
        }
    }
    let arity = wire_fields.len();
    // wire 位置 → 影子字段（原字段）下标：skip / PhantomData 字段不占 wire 位置。
    let wire_shadow_index_arms: Vec<TokenStream2> = wire_fields
        .iter()
        .enumerate()
        .map(|(wire_index, field)| {
            let shadow_index = field.index;
            quote! { #wire_index => #shadow_index, }
        })
        .collect();
    let first_shadow_index = wire_fields
        .first()
        .map(|field| field.index)
        .unwrap_or(0usize);
    let advance_shadow_index = quote! {
        match __next_index {
            #(#wire_shadow_index_arms)*
            _ => 0usize,
        }
    };
    // 可选叶子字段的 `null` 接受方案：
    //
    // tuple struct 的字段位置固定，`None` 必须占一个显式 null（不能像具名 struct
    // 那样在 `OptionRepr::Absent` 下省略）。而格式层只在 `OptionRepr::Null` 时把
    // `Null` 当作 `NeedValue` 的值。因此包裹器在把影子的 `NeedValue { kind }` 转给
    // 格式层时，把可选叶子字段升级为 `NeedValueOneOf { kind | Unit }`；收到
    // `Value { Unit, Null }` 时再还原成该字段期望的 kind 转发给影子（影子的叶子值
    // arm 会校验 kind，且已按 `ValueRef::Null` 落 `None`）。
    let mut optional_leaf_accept_arms: Vec<TokenStream2> = Vec::new();
    let mut optional_leaf_kind_arms: Vec<TokenStream2> = Vec::new();
    for (wire_index, field) in wire_fields.iter().enumerate() {
        if field.presence != Presence::Optional || field.adapter_.decode_.is_some() {
            continue;
        }
        let Some(kind) = optional_leaf_kind_(field) else {
            continue;
        };
        let kind_tokens = kind.token_kind();
        optional_leaf_kind_arms.push(quote! {
            #wire_index => ::core::option::Option::Some(#kind_tokens),
        });
        optional_leaf_accept_arms.push(quote! {
            #wire_index => ::abs_denco::message::DecodeAction::NeedValueOneOf {
                kinds: ::abs_denco::message::TokenKindMask::from_kind(kind)
                    .union(::abs_denco::message::TokenKindMask::UNIT),
            },
        });
    }
    // 把影子 parser 返回的动作按当前字段位置改写：可选叶子字段的 `NeedValue`
    // 升级为可接受 `null` 的 `NeedValueOneOf`。三个返回动作的位置都要经过它。
    let rewrite_action = |index_expr: TokenStream2, action: &Ident| -> TokenStream2 {
        quote! {
            let #action = match #action {
                ::abs_denco::message::DecodeAction::NeedValue { kind } => {
                    match #index_expr {
                        #(#optional_leaf_accept_arms)*
                        _ => ::abs_denco::message::DecodeAction::NeedValue { kind },
                    }
                }
                __other => __other,
            };
        }
    };
    let rewrite_action_start = rewrite_action(quote! { 0usize }, &format_ident!("__next"));
    let rewrite_action_next = rewrite_action(quote! { __next_index }, &format_ident!("__next"));
    let shadow_params = schema.decode_entry_impl_params_();
    let shadow_where_preds = filter_non_self_predicates_(schema.machine_where_predicates_());
    let shadow_where = schema_::where_tokens_(&shadow_where_preds);
    let shadow_def_emit = quote! {
        #[allow(non_camel_case_types, dead_code)]
        struct #shadow_ident<#(#shadow_params),*> #shadow_where {
            #(#shadow_field_defs_emit)*
        }
    };
    let shadow_def_parse = quote! {
        #[allow(non_camel_case_types, dead_code)]
        struct #shadow_ident<#(#shadow_params),*> #shadow_where {
            #(#shadow_field_defs_parse)*
        }
    };
    let shadow_input: zyn::syn::DeriveInput =
        zyn::syn::parse2(shadow_def_parse).map_err(|error| {
            Error::new_spanned(ident, format!("tuple struct 影子类型解析失败：{error}"))
        })?;
    let shadow_schema = schema_::parse_schema_(&shadow_input)?;
    let shadow_struct_schema = match &shadow_schema.shape {
        schema_::TypeShape::Struct(struct_schema) if !struct_schema.tuple_ => struct_schema,
        _ => {
            return Err(Error::new_spanned(
                ident,
                "内部错误：tuple struct 影子 schema 不是具名 struct",
            ));
        }
    };
    let shadow_ty = shadow_schema.self_ty_tokens_();
    let shadow_decode_tokens =
        crate::decode_::expand_struct_decode_(&shadow_schema, shadow_struct_schema)?;

    // ---- 影子输出 → tuple struct 构造表达式 ----
    let mut constructor_exprs: Vec<TokenStream2> = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            let ty = &field.ty;
            constructor_exprs.push(quote! { <#ty as ::core::default::Default>::default() });
        } else {
            let f_ident = format_ident!("__f{}", field.index);
            constructor_exprs.push(quote! { __shadow.#f_ident });
        }
    }
    let construct_expr = quote! { #ident(#(#constructor_exprs),*) };

    // ---- 外层序列翻译 decoder ----
    let mut wrapper_params: Vec<TokenStream2> = schema.decode_entry_impl_params_();
    wrapper_params.push(quote! { __D });
    let mut wrapper_where_preds = schema.machine_where_predicates_();
    wrapper_where_preds.extend(schema.allocator_outlives_bounds_());
    wrapper_where_preds.push(quote! {
        __D: ::abs_denco::message::TrMessageDecoder<Output = #shadow_ty>
    });
    let wrapper_where = schema_::where_tokens_(&wrapper_where_preds);
    let wrapper_args: Vec<TokenStream2> = user_generic_args
        .iter()
        .cloned()
        .chain(core::iter::once(quote! { __D }))
        .collect();

    let wrapper_tokens = quote! {
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum #state_ident {
            Start,
            Elements(usize),
            EndSeq,
            Done,
        }

        #[allow(non_camel_case_types)]
        struct #wrapper_ident<#(#wrapper_params),*> #wrapper_where {
            inner_: ::core::option::Option<__D>,
            state_: #state_ident,
            value_depth_: usize,
            output_: ::core::option::Option<#self_ty>,
            marker_: ::core::marker::PhantomData<fn() -> #self_ty>,
        }

        impl<#(#wrapper_params),*> #wrapper_ident<#(#wrapper_args),*> #wrapper_where {
            fn new_(inner_: __D) -> Self {
                Self {
                    inner_: ::core::option::Option::Some(inner_),
                    state_: #state_ident::Start,
                    value_depth_: 0usize,
                    output_: ::core::option::Option::None,
                    marker_: ::core::marker::PhantomData,
                }
            }
        }

        #[automatically_derived]
        impl<#(#wrapper_params),*> ::abs_denco::message::TrMessageDecoder
            for #wrapper_ident<#(#wrapper_args),*> #wrapper_where
        {
            type Output = #self_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                ::abs_denco::message::DecodeAction::NeedSeqBegin
            }

            fn on_event(
                &mut self,
                __event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                use ::abs_denco::message::{
                    DecodeAction, FieldKey, TokenEvent, TrMessageError,
                };
                match self.state_ {
                    #state_ident::Start => {
                        let TokenEvent::SeqBegin { count } = __event else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        if let ::core::option::Option::Some(__count) = count
                            && __count != #arity
                        {
                            return ::core::result::Result::Err(
                                TrMessageError::CountMismatch,
                            );
                        }
                        {
                            let Some(__inner) = self.inner_.as_mut() else {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            };
                            let _ = __inner.on_event(TokenEvent::StructBegin { count })?;
                        }
                        if #arity == 0usize {
                            {
                                let Some(__inner) = self.inner_.as_mut() else {
                                    return ::core::result::Result::Err(
                                        TrMessageError::UnexpectedToken,
                                    );
                                };
                                let _ = __inner.on_event(TokenEvent::StructEnd)?;
                            }
                            let Some(__inner) = self.inner_.take() else {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            };
                            let __shadow = match __inner.finish() {
                                ::core::result::Result::Ok(__shadow) => __shadow,
                                ::core::result::Result::Err(_) => {
                                    return ::core::result::Result::Err(
                                        TrMessageError::UnexpectedToken,
                                    );
                                }
                            };
                            self.output_ = ::core::option::Option::Some(#construct_expr);
                            self.state_ = #state_ident::EndSeq;
                            return ::core::result::Result::Ok(DecodeAction::NeedSeqEnd);
                        }
                        let __next = {
                            let Some(__inner) = self.inner_.as_mut() else {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            };
                            __inner.on_event(TokenEvent::FieldKey(FieldKey::Index(#first_shadow_index)))?
                        };
                        #rewrite_action_start
                        self.state_ = #state_ident::Elements(0usize);
                        ::core::result::Result::Ok(__next)
                    }
                    #state_ident::Elements(__index) => {
                        // 可选叶子字段：把 `null` 还原成该字段期望的 kind（见上方
                        // `optional_leaf_accept_arms` 的说明）。
                        let __expected_kind = match __index {
                            #(#optional_leaf_kind_arms)*
                            _ => ::core::option::Option::None,
                        };
                        let __event = match __event {
                            ::abs_denco::message::TokenEvent::Value {
                                kind: ::abs_denco::message::TokenKind::Unit,
                                value: ::abs_denco::message::ValueRef::Null,
                            } => match __expected_kind {
                                ::core::option::Option::Some(__kind) => {
                                    ::abs_denco::message::TokenEvent::Value {
                                        kind: __kind,
                                        value: ::abs_denco::message::ValueRef::Null,
                                    }
                                }
                                ::core::option::Option::None => {
                                    ::abs_denco::message::TokenEvent::Value {
                                        kind: ::abs_denco::message::TokenKind::Unit,
                                        value: ::abs_denco::message::ValueRef::Null,
                                    }
                                }
                            },
                            __other => __other,
                        };
                        // 跟踪当前字段值的复合事件嵌套深度：嵌套子 parser（如字段
                        // 类型是用户 struct）也会返回 `NeedFieldOrEnd`，只有深度回到
                        // 0 时那才是「外层字段完成」。
                        match &__event {
                            TokenEvent::StructBegin { .. }
                            | TokenEvent::SeqBegin { .. }
                            | TokenEvent::MapBegin { .. }
                            | TokenEvent::EnumBegin { .. } => {
                                self.value_depth_ += 1usize;
                            }
                            TokenEvent::StructEnd
                            | TokenEvent::SeqEnd
                            | TokenEvent::MapEnd
                            | TokenEvent::EnumEnd => {
                                self.value_depth_ =
                                    self.value_depth_.saturating_sub(1usize);
                            }
                            _ => {}
                        }
                        let __action = {
                            let Some(__inner) = self.inner_.as_mut() else {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            };
                            __inner.on_event(__event)?
                        };
                        let __action = match __action {
                            ::abs_denco::message::DecodeAction::NeedValue { kind } => {
                                match __index {
                                    #(#optional_leaf_accept_arms)*
                                    _ => {
                                        ::abs_denco::message::DecodeAction::NeedValue {
                                            kind,
                                        }
                                    }
                                }
                            }
                            __other => __other,
                        };
                        if matches!(__action, DecodeAction::NeedFieldOrEnd)
                            && self.value_depth_ == 0usize
                        {
                            let __next_index = __index + 1usize;
                            if __next_index < #arity {
                                let __next = {
                                    let Some(__inner) = self.inner_.as_mut() else {
                                        return ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        );
                                    };
                                    __inner.on_event(TokenEvent::FieldKey(
                                        FieldKey::Index(#advance_shadow_index),
                                    ))?
                                };
                                #rewrite_action_next
                                self.state_ = #state_ident::Elements(__next_index);
                                ::core::result::Result::Ok(__next)
                            } else {
                                {
                                    let Some(__inner) = self.inner_.as_mut() else {
                                        return ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        );
                                    };
                                    let _ = __inner.on_event(TokenEvent::StructEnd)?;
                                }
                                let Some(__inner) = self.inner_.take() else {
                                    return ::core::result::Result::Err(
                                        TrMessageError::UnexpectedToken,
                                    );
                                };
                                let __shadow = match __inner.finish() {
                                    ::core::result::Result::Ok(__shadow) => __shadow,
                                    ::core::result::Result::Err(_) => {
                                        return ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        );
                                    }
                                };
                                self.output_ = ::core::option::Option::Some(#construct_expr);
                                self.state_ = #state_ident::EndSeq;
                                ::core::result::Result::Ok(DecodeAction::NeedSeqEnd)
                            }
                        } else if matches!(__action, DecodeAction::Done) {
                            ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                        } else {
                            ::core::result::Result::Ok(__action)
                        }
                    }
                    #state_ident::EndSeq => match __event {
                        TokenEvent::SeqEnd => {
                            self.state_ = #state_ident::Done;
                            ::core::result::Result::Ok(DecodeAction::Done)
                        }
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                    #state_ident::Done => {
                        ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                    }
                }
            }

            fn finish(mut self) -> ::core::result::Result<Self::Output, Self> {
                match self.output_.take() {
                    ::core::option::Option::Some(__value) => {
                        ::core::result::Result::Ok(__value)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }
    };

    // ---- 外层入口与 TrDecode impl ----
    let delegate = crate::decode_::delegate_decode_(schema)?;
    let tr_decode_impl = crate::decode_::build_tr_decode_impl_(schema, delegate.as_ref());
    let entry_impl_params = schema.decode_entry_impl_params_();
    let entry_where = schema_::where_tokens_(&schema.user_where_predicates_());
    let decoder_name = &schema.decoder_name;

    // 公共约束：与具名 struct 的入口一致（用户 where + allocator 生命周期 +
    // 借用切片元素 outlives + 泛型委托基础约束）。
    let mut common_bounds = schema.machine_where_predicates_();
    common_bounds.extend(schema.allocator_outlives_bounds_());
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        if let Some((lifetime, elem_ty)) = schema_::borrowed_slice_ty_parts_(&field.ty) {
            common_bounds.push(quote! { #elem_ty: #lifetime });
        }
    }
    if let Some(delegate) = &delegate {
        common_bounds.extend(delegate.base_bounds_.iter().cloned());
    }
    let trait_impl_where = schema_::where_tokens_(&common_bounds);

    let provider_allocators: Vec<&Ident> = schema.allocator_params_();
    let provider_generic_idents = schema.decode_provider_args_();
    let provider_param_idents: Vec<Ident> = (0usize..provider_allocators.len())
        .map(schema_::provider_param_ident_)
        .collect();
    let wrapper_explicit_args: Vec<TokenStream2> = user_generic_args
        .iter()
        .cloned()
        .chain(core::iter::once(quote! { _ }))
        .collect();
    let wrap_expr = |inner_expr: TokenStream2| -> TokenStream2 {
        quote! {
            #wrapper_ident::<#(#wrapper_explicit_args),*>::new_(#inner_expr)
        }
    };

    // 旧入口 `denco_decoder`（0 / 1 / ≥2 allocator 都生成；0 allocator + 委托
    // 额外需要 delegate 的 Global 约束）。
    let mut old_bounds = common_bounds.clone();
    if provider_allocators.is_empty() {
        if let Some(delegate) = &delegate {
            old_bounds.extend(delegate.global_bounds_.iter().cloned());
        }
    } else {
        old_bounds.extend(schema.allocator_default_bounds_());
    }
    let old_where = schema_::where_tokens_(&old_bounds);
    let old_body = wrap_expr(quote! { <#shadow_ty>::denco_decoder(config) });

    // 0 allocator + 委托：`__denco_decoder_ctx_` 转交影子 parser。
    let ctx_entry = if provider_allocators.is_empty()
        && let Some(delegate) = &delegate
    {
        let alloc_ty = delegate
            .alloc_ty_
            .as_ref()
            .expect("0 allocator 委托必须有 Alloc 类型");
        let ctx_body = wrap_expr(quote! { <#shadow_ty>::__denco_decoder_ctx_(__ctx) });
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
                #ctx_body
            }
        }
    } else {
        quote! {}
    };

    // 1 allocator：公开 `denco_decoder_in(alloc, config)`。
    let public_in_entry = if provider_allocators.len() == 1usize {
        let allocator = provider_allocators[0usize];
        let decoder_in_name = format_ident!("{}_in", decoder_name);
        let mut in_bounds: Vec<TokenStream2> = vec![quote! { #allocator: ::core::clone::Clone }];
        in_bounds.extend(common_bounds.iter().cloned());
        let in_where = schema_::where_tokens_(&in_bounds);
        let in_body = wrap_expr(quote! { <#shadow_ty>::denco_decoder_in(alloc, config) });
        quote! {
            /// 构造格式无关的解码 parser，所有容器分配进入调用方给出的 allocator。
            ///
            /// 要求 `A: Allocator + Clone`（不要求 `Default`）；类型声明上的约束
            /// 与生命周期约束原样转发。
            #[automatically_derived]
            pub fn #decoder_in_name(
                alloc: #allocator,
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                + use<#(#user_generic_args),*>
            #in_where
            {
                #in_body
            }
        }
    } else {
        quote! {}
    };

    // ≥1 allocator：隐藏 provider 入口 `__denco_decoder_in_`（跨 crate 子机组合与
    // `TrDecode` 入口使用）。
    let hidden_entry = if provider_allocators.is_empty() {
        quote! {}
    } else {
        let hidden_generic_params = schema.decode_provider_params_();
        let hidden_params: Vec<TokenStream2> = provider_generic_idents
            .iter()
            .zip(&provider_param_idents)
            .map(|(generic, param)| quote! { #param: #generic })
            .collect();
        let mut hidden_use_args: Vec<TokenStream2> = user_generic_args.clone();
        hidden_use_args.extend(
            provider_generic_idents
                .iter()
                .map(|ident| quote! { #ident }),
        );
        let hidden_body = wrap_expr(quote! {
            <#shadow_ty>::__denco_decoder_in_(#(#provider_param_idents),*, config)
        });
        quote! {
            /// 构造格式无关的解码 parser（显式 allocator 实例；derive 生成物内部使用）。
            #[doc(hidden)]
            #[automatically_derived]
            pub fn __denco_decoder_in_<#(#hidden_generic_params),*>(
                #(#hidden_params,)*
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                + use<#(#hidden_use_args),*>
            #trait_impl_where
            {
                #hidden_body
            }
        }
    };

    let entries = quote! {
        impl<#(#entry_impl_params),*> #self_ty
        #entry_where
        {
            /// 构造格式无关的解码 parser（tuple struct 按字段序列解码）。
            #[automatically_derived]
            pub fn #decoder_name(
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self>
                + use<#(#user_generic_args),*>
            #old_where
            {
                #old_body
            }

            #public_in_entry
            #ctx_entry
            #hidden_entry
        }
    };

    Ok(quote! {
        #shadow_def_emit
        #shadow_decode_tokens
        #wrapper_tokens
        #entries
        #tr_decode_impl
    })
}
