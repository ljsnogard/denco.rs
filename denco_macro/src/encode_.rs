//! derive 编码侧代码生成：为每个用户类型生成私有 generator 状态机与
//! `denco_encoder` 入口。
//!
//! 生成物形状（方案 A，见 `dev-notes/2026-12-05-derive-user-entry.md`）：
//!
//! - 私有 `__DencoEncode{Type}` 实现 `TrMessageEncoder<'v>`；
//! - 用户类型上生成 inherent
//!   `pub fn denco_encoder(&MessageConfig) -> impl TrMessageEncoder<'_>`。
//!
//! generator 是 eager cursor 状态机：发出动作时立即推进状态，`ack` 只用于
//! 嵌套子机路由（阶段 D-③）。已落地阶段 D-①（具名 struct 的 leaf / leaf 序列 /
//! leaf Option 字段）与阶段 D-②（enum 四种 variant）。

use zyn::{
    proc_macro2::{Ident, TokenStream as TokenStream2},
    quote::{format_ident, quote},
    syn::{Error, Result},
};

use crate::schema_::{
    EnumSchema, FieldSchema, LeafKind, Presence, StructSchema, TypeSchema, TypeShape,
    VariantSchema, VariantShape, WireShape,
};

/// 生成编码侧代码（trait impl + inherent 入口）。
pub(crate) fn expand_encode_(schema: &TypeSchema) -> Result<TokenStream2> {
    match &schema.shape {
        TypeShape::Struct(struct_schema) => expand_struct_encode_(schema, struct_schema),
        TypeShape::Enum(enum_schema) => expand_enum_encode_(schema, enum_schema),
    }
}

/// 字段是否写出的表达式；`__value` 是生成的 `&'v 用户类型` 局部变量，
/// `config` 是配置访问表达式（`new_` 里是参数，`next` 里是 `self.config_`）。
fn present_expr_(field: &FieldSchema, config: TokenStream2) -> TokenStream2 {
    match field.presence {
        Presence::Skipped => quote! { false },
        Presence::Required | Presence::Default => quote! { true },
        Presence::Optional => {
            let field_ident = &field.ident;
            quote! {
                #config.option_repr == ::abs_denco::message::OptionRepr::Null
                    || __value.#field_ident.is_some()
            }
        }
    }
}

/// 生成 struct 的 generator 状态机与 `denco_encoder` 入口。
fn expand_struct_encode_(
    schema: &TypeSchema,
    struct_schema: &StructSchema,
) -> Result<TokenStream2> {
    let ident = &schema.ident;
    let encoder_ident = format_ident!("__DencoEncode{}", ident);
    let state_ident = format_ident!("__DencoEncode{}State", ident);
    let tag_width = schema.tag_width.tokens();
    let encoder_name = &schema.encoder_name;
    let fields = &struct_schema.fields;
    let field_count = fields.len();

    let count_exprs: Vec<TokenStream2> = fields
        .iter()
        .map(|field| {
            let present = present_expr_(field, quote! { config });
            quote! { if #present { __count += 1usize; } }
        })
        .collect();

    let scan_checks: Vec<TokenStream2> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let present = present_expr_(field, quote! { self.config_ });
            quote! {
                if __index == #index {
                    if #present {
                        break;
                    }
                    __index += 1usize;
                    continue;
                }
            }
        })
        .collect();

    let dispatch_arms: Vec<TokenStream2> = fields
        .iter()
        .filter(|field| field.presence != Presence::Skipped)
        .map(|field| build_encode_field_arm_(field, state_ident.clone()))
        .collect();
    let seq_begin_arms: Vec<TokenStream2> = fields
        .iter()
        .filter_map(|field| build_encode_seq_begin_arm_(field, state_ident.clone()))
        .collect();
    let seq_elem_arms: Vec<TokenStream2> = fields
        .iter()
        .filter_map(|field| build_encode_seq_elem_arm_(field, state_ident.clone()))
        .collect();
    let field_end_arms: Vec<TokenStream2> = fields
        .iter()
        .filter_map(|field| build_encode_field_end_arm_(field, state_ident.clone()))
        .collect();

    Ok(quote! {
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum #state_ident {
            Start,
            Fields(usize),
            FieldBegin(usize),
            SeqElem(usize, usize),
            FieldEnd(usize),
            Done,
        }

        #[allow(non_camel_case_types)]
        struct #encoder_ident<'v> {
            value_: &'v #ident,
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            count_: usize,
        }

        impl<'v> #encoder_ident<'v> {
            fn new_(
                __value: &'v #ident,
                config: ::abs_denco::message::MessageConfig,
            ) -> Self {
                let mut __count = 0usize;
                #(#count_exprs)*
                #encoder_ident {
                    value_: __value,
                    config_: config,
                    state_: #state_ident::Start,
                    count_: __count,
                }
            }
        }

        #[automatically_derived]
        impl<'v> ::abs_denco::message::TrMessageEncoder<'v> for #encoder_ident<'v> {
            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                use ::abs_denco::message::EncodeAction;
                let __value = self.value_;
                let __tag_width =
                    <Self as ::abs_denco::message::TrMessageEncoder<'v>>::TAG_WIDTH;
                match self.state_ {
                    #state_ident::Start => {
                        self.state_ = #state_ident::Fields(0usize);
                        EncodeAction::WriteStructBegin {
                            count: self.count_,
                            key_width: __tag_width,
                        }
                    }
                    #state_ident::Fields(__cursor) => {
                        let mut __index = __cursor;
                        loop {
                            if __index >= #field_count {
                                self.state_ = #state_ident::Done;
                                return EncodeAction::WriteStructEnd;
                            }
                            #(#scan_checks)*
                            __index += 1usize;
                        }
                        match __index {
                            #(#dispatch_arms)*
                            _ => {
                                self.state_ = #state_ident::Done;
                                EncodeAction::WriteStructEnd
                            }
                        }
                    }
                    #state_ident::FieldBegin(__index) => match __index {
                        #(#seq_begin_arms)*
                        _ => EncodeAction::WriteStructEnd,
                    },
                    #state_ident::SeqElem(__index, __offset) => match __index {
                        #(#seq_elem_arms)*
                        _ => EncodeAction::WriteStructEnd,
                    },
                    #state_ident::FieldEnd(__index) => match __index {
                        #(#field_end_arms)*
                        _ => EncodeAction::WriteStructEnd,
                    },
                    #state_ident::Done => EncodeAction::Done,
                }
            }

            fn ack(&mut self, _ack: ::abs_denco::message::EncodeAck) {}
        }

        impl #ident {
            /// 构造借用 `self` 的格式无关编码 generator。
            ///
            /// `config` 为复合层消息策略（`Option` 表示决定 `None` 字段是否
            /// 省略；编码侧由 generator 执行）。
            #[automatically_derived]
            pub fn #encoder_name(
                &self,
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageEncoder<'_> {
                #encoder_ident::new_(self, *config)
            }
        }
    })
}

/// 生成 `Fields` 状态命中字段后的动作（leaf 直接 `WriteField`，序列先
/// `WriteFieldBegin`）。
fn build_encode_field_arm_(field: &FieldSchema, state_ident: Ident) -> TokenStream2 {
    let index = field.index;
    let field_ident = &field.ident;
    let name = &field.name;
    let tag = field.tag;
    let kind_tokens = field_kind_tokens_(field);
    let field_ref = quote! {
        ::abs_denco::message::FieldRef {
            index: #index,
            name: #name,
            tag: #tag,
        }
    };
    match field.wire {
        WireShape::Leaf(kind) => {
            let value_expr = leaf_field_value_expr_(field, kind);
            quote! {
                #index => {
                    self.state_ = #state_ident::Fields(#index + 1usize);
                    EncodeAction::WriteField {
                        field: #field_ref,
                        key_width: __tag_width,
                        kind: #kind_tokens,
                        value: #value_expr,
                    }
                }
            }
        }
        WireShape::VecLeaf { .. } => {
            let _ = field_ident;
            quote! {
                #index => {
                    self.state_ = #state_ident::FieldBegin(#index);
                    EncodeAction::WriteFieldBegin {
                        field: #field_ref,
                        key_width: __tag_width,
                    }
                }
            }
        }
        WireShape::UserType => quote! {
            #index => {
                self.state_ = #state_ident::Done;
                EncodeAction::WriteStructEnd
            }
        },
    }
}

/// 字段 wire 形态对应的协议 kind。
fn field_kind_tokens_(field: &FieldSchema) -> TokenStream2 {
    match field.wire {
        WireShape::Leaf(kind) => kind.token_kind(),
        WireShape::VecLeaf { kind, .. } => kind.token_kind(),
        WireShape::UserType => quote!(::abs_denco::message::TokenKind::Unit),
    }
}

/// 生成叶子字段的 `ValueRef` 表达式。
fn leaf_field_value_expr_(field: &FieldSchema, kind: LeafKind) -> TokenStream2 {
    let field_ident = &field.ident;
    if kind == LeafKind::Unit {
        return quote! { ::abs_denco::message::ValueRef::Null };
    }
    if field.presence == Presence::Optional {
        let payload_expr = leaf_payload_from_ref_(kind, quote! { __inner });
        return quote! {
            match __value.#field_ident.as_ref() {
                ::core::option::Option::Some(__inner) => #payload_expr,
                ::core::option::Option::None => ::abs_denco::message::ValueRef::Null,
            }
        };
    }
    leaf_payload_from_ref_(kind, quote! { (&__value.#field_ident) })
}

/// 从 `&T` 生成 `ValueRef` 载荷表达式。
fn leaf_payload_from_ref_(kind: LeafKind, reference: TokenStream2) -> TokenStream2 {
    match kind {
        LeafKind::Unit => quote! { ::abs_denco::message::ValueRef::Null },
        LeafKind::String => quote! {
            ::abs_denco::message::ValueRef::String(
                ::core::convert::AsRef::<str>::as_ref(#reference),
            )
        },
        LeafKind::Bytes => quote! {
            ::abs_denco::message::ValueRef::Bytes(
                ::core::convert::AsRef::<[u8]>::as_ref(#reference),
            )
        },
        other => {
            let variant = other.value_variant();
            quote! { #variant(*#reference) }
        }
    }
}

/// 生成 `FieldBegin` 状态的动作：序列写 `WriteSeqBegin`，Optional 容器 None
/// 在 `OptionRepr::Null` 下写 `WriteValue{Null}`。
fn build_encode_seq_begin_arm_(field: &FieldSchema, state_ident: Ident) -> Option<TokenStream2> {
    let WireShape::VecLeaf { kind, .. } = field.wire else {
        return None;
    };
    let index = field.index;
    let field_ident = &field.ident;
    let kind_tokens = kind.token_kind();
    let body = if field.presence == Presence::Optional {
        quote! {
            match __value.#field_ident.as_ref() {
                ::core::option::Option::Some(__vec) => {
                    let __len = __vec.len();
                    self.state_ = #state_ident::SeqElem(#index, 0usize);
                    EncodeAction::WriteSeqBegin { count: __len }
                }
                ::core::option::Option::None => {
                    self.state_ = #state_ident::FieldEnd(#index);
                    EncodeAction::WriteValue {
                        kind: #kind_tokens,
                        value: ::abs_denco::message::ValueRef::Null,
                    }
                }
            }
        }
    } else {
        quote! {
            let __vec = &__value.#field_ident;
            let __len = __vec.len();
            self.state_ = #state_ident::SeqElem(#index, 0usize);
            EncodeAction::WriteSeqBegin { count: __len }
        }
    };
    Some(quote! {
        #index => { #body }
    })
}

/// 生成 `SeqElem` 状态的动作：写元素或收尾 `WriteSeqEnd`。
fn build_encode_seq_elem_arm_(field: &FieldSchema, state_ident: Ident) -> Option<TokenStream2> {
    let WireShape::VecLeaf {
        kind,
        elem_optional,
    } = field.wire
    else {
        return None;
    };
    let index = field.index;
    let field_ident = &field.ident;
    let kind_tokens = kind.token_kind();
    let vec_access = if field.presence == Presence::Optional {
        quote! {
            match __value.#field_ident.as_ref() {
                ::core::option::Option::Some(__vec) => __vec,
                ::core::option::Option::None => {
                    return EncodeAction::WriteSeqEnd;
                }
            }
        }
    } else {
        quote! { (&__value.#field_ident) }
    };
    let element = if kind == LeafKind::Unit {
        quote! { ::abs_denco::message::ValueRef::Null }
    } else if elem_optional {
        let payload_expr = leaf_payload_from_ref_(kind, quote! { __inner });
        quote! {
            match __elem {
                ::core::option::Option::Some(__inner) => #payload_expr,
                ::core::option::Option::None => ::abs_denco::message::ValueRef::Null,
            }
        }
    } else {
        leaf_payload_from_ref_(kind, quote! { __elem })
    };
    Some(quote! {
        #index => {
            let __vec = #vec_access;
            if __offset < __vec.len() {
                let __elem = &__vec[__offset];
                self.state_ = #state_ident::SeqElem(#index, __offset + 1usize);
                EncodeAction::WriteValue {
                    kind: #kind_tokens,
                    value: #element,
                }
            } else {
                self.state_ = #state_ident::FieldEnd(#index);
                EncodeAction::WriteSeqEnd
            }
        }
    })
}

/// 生成 `FieldEnd` 状态的动作：写 `WriteFieldEnd` 并推进到下一个字段。
fn build_encode_field_end_arm_(field: &FieldSchema, state_ident: Ident) -> Option<TokenStream2> {
    if !matches!(field.wire, WireShape::VecLeaf { .. }) {
        return None;
    }
    let index = field.index;
    Some(quote! {
        #index => {
            self.state_ = #state_ident::Fields(#index + 1usize);
            EncodeAction::WriteFieldEnd
        }
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// enum（阶段 D-②）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成 enum payload 的绑定语句：把 `__value` 拆成 payload 引用变量
/// （`__inner` / `__e{n}` / `__f{field_index}`）。
fn variant_bindings_(ident: &Ident, variant: &VariantSchema) -> TokenStream2 {
    let variant_ident = &variant.ident;
    match &variant.shape {
        VariantShape::Unit => quote! {
            let _ = __value;
        },
        VariantShape::Newtype(_) => quote! {
            let #ident::#variant_ident(__inner) = __value else {
                return ::abs_denco::message::EncodeAction::Done;
            };
        },
        VariantShape::Tuple(elements) => {
            let bindings: Vec<Ident> = (0usize..elements.len())
                .map(|index| format_ident!("__e{}", index))
                .collect();
            quote! {
                let #ident::#variant_ident(#(#bindings),*) = __value else {
                    return ::abs_denco::message::EncodeAction::Done;
                };
            }
        }
        VariantShape::Struct(struct_schema) => {
            let named: Vec<TokenStream2> = struct_schema
                .fields
                .iter()
                .filter(|field| field.presence != Presence::Skipped)
                .map(|field| {
                    let field_ident = &field.ident;
                    let binding = format_ident!("__f{}", field.index);
                    quote! { #field_ident: #binding }
                })
                .collect();
            let has_skipped = struct_schema
                .fields
                .iter()
                .any(|field| field.presence == Presence::Skipped);
            if has_skipped {
                quote! {
                    let #ident::#variant_ident { #(#named,)* .. } = __value else {
                        return ::abs_denco::message::EncodeAction::Done;
                    };
                }
            } else {
                quote! {
                    let #ident::#variant_ident { #(#named),* } = __value else {
                        return ::abs_denco::message::EncodeAction::Done;
                    };
                }
            }
        }
    }
}

/// 生成「按绑定变量判断字段是否写出」的表达式。
fn present_expr_for_binding_(field: &FieldSchema, binding: &Ident) -> TokenStream2 {
    match field.presence {
        Presence::Skipped => quote! { false },
        Presence::Required | Presence::Default => quote! { true },
        Presence::Optional => quote! {
            self.config_.option_repr == ::abs_denco::message::OptionRepr::Null
                || #binding.is_some()
        },
    }
}

/// 生成 enum generator 的状态机与 `denco_encoder` 入口。
fn expand_enum_encode_(schema: &TypeSchema, enum_schema: &EnumSchema) -> Result<TokenStream2> {
    let ident = &schema.ident;
    let encoder_ident = format_ident!("__DencoEncode{}", ident);
    let state_ident = format_ident!("__DencoEncode{}State", ident);
    let tag_width = schema.tag_width.tokens();
    let encoder_name = &schema.encoder_name;
    let variants = &enum_schema.variants;
    for variant in variants {
        validate_variant_payload_encode_(variant)?;
    }

    let mut variant_index_arms: Vec<TokenStream2> = Vec::new();
    let mut variant_tag_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_seq_arms: Vec<TokenStream2> = Vec::new();
    let mut tuple_arms: Vec<TokenStream2> = Vec::new();
    let mut fields_arms: Vec<TokenStream2> = Vec::new();
    let mut field_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut field_seq_arms: Vec<TokenStream2> = Vec::new();
    let mut field_end_arms: Vec<TokenStream2> = Vec::new();

    for (variant_index, variant) in variants.iter().enumerate() {
        let variant_ident = &variant.ident;
        let bindings = variant_bindings_(ident, variant);
        // new_ 里的 variant 下标判定。
        let pattern = match &variant.shape {
            VariantShape::Unit => quote! { #ident::#variant_ident },
            VariantShape::Newtype(_) | VariantShape::Tuple(_) => {
                quote! { #ident::#variant_ident(..) }
            }
            VariantShape::Struct(_) => quote! { #ident::#variant_ident { .. } },
        };
        variant_index_arms.push(quote! {
            #pattern => #variant_index,
        });
        let variant_tag = variant.tag;
        let variant_name = variant.name.as_str();
        variant_tag_arms.push(quote! {
            #variant_index => {
                self.state_ = #state_ident::Payload(#variant_index);
                ::abs_denco::message::EncodeAction::WriteVariantTag {
                    tag: #variant_tag,
                    width: __tag_width,
                    name: #variant_name,
                }
            }
        });
        match &variant.shape {
            VariantShape::Unit => {
                payload_arms.push(quote! {
                    #variant_index => {
                        #bindings
                        self.state_ = #state_ident::UnionEnd;
                        ::abs_denco::message::EncodeAction::WriteValue {
                            kind: ::abs_denco::message::TokenKind::Unit,
                            value: ::abs_denco::message::ValueRef::Null,
                        }
                    }
                });
            }
            VariantShape::Newtype(element) => match element.wire {
                WireShape::Leaf(kind) => {
                    let kind_tokens = kind.token_kind();
                    let value_expr = if kind == LeafKind::Unit {
                        quote! { ::abs_denco::message::ValueRef::Null }
                    } else {
                        leaf_payload_from_ref_(kind, quote! { __inner })
                    };
                    payload_arms.push(quote! {
                        #variant_index => {
                            #bindings
                            self.state_ = #state_ident::UnionEnd;
                            ::abs_denco::message::EncodeAction::WriteValue {
                                kind: #kind_tokens,
                                value: #value_expr,
                            }
                        }
                    });
                }
                WireShape::VecLeaf {
                    kind,
                    elem_optional,
                } => {
                    let kind_tokens = kind.token_kind();
                    let _ = elem_optional;
                    payload_arms.push(quote! {
                        #variant_index => {
                            #bindings
                            let __len = __inner.len();
                            self.state_ = #state_ident::PayloadSeq(#variant_index, 0usize);
                            ::abs_denco::message::EncodeAction::WriteSeqBegin { count: __len }
                        }
                    });
                    let element = enum_seq_element_expr_(kind, elem_optional, quote! { __elem });
                    payload_seq_arms.push(quote! {
                        #variant_index => {
                            #bindings
                            if __offset < __inner.len() {
                                let __elem = &__inner[__offset];
                                self.state_ = #state_ident::PayloadSeq(#variant_index, __offset + 1usize);
                                ::abs_denco::message::EncodeAction::WriteValue {
                                    kind: #kind_tokens,
                                    value: #element,
                                }
                            } else {
                                self.state_ = #state_ident::UnionEnd;
                                ::abs_denco::message::EncodeAction::WriteSeqEnd
                            }
                        }
                    });
                }
                WireShape::UserType => {
                    return Err(Error::new_spanned(
                        ident,
                        "denco derive 暂不支持 enum payload 为嵌套用户类型（阶段 D-③ 实现）",
                    ));
                }
            },
            VariantShape::Tuple(elements) => {
                let arity = elements.len();
                payload_arms.push(quote! {
                    #variant_index => {
                        #bindings
                        self.state_ = #state_ident::TupleValue(#variant_index, 0usize);
                        ::abs_denco::message::EncodeAction::WriteSeqBegin { count: #arity }
                    }
                });
                let mut element_arms: Vec<TokenStream2> = Vec::new();
                for (element_index, element) in elements.iter().enumerate() {
                    let kind = match element.wire {
                        WireShape::Leaf(kind) => kind,
                        _ => {
                            return Err(Error::new_spanned(
                                &element.ty,
                                "denco derive 暂不支持 tuple variant 元素为非 leaf（阶段 D-③ 实现）",
                            ));
                        }
                    };
                    let kind_tokens = kind.token_kind();
                    let binding = format_ident!("__e{}", element_index);
                    let value_expr = if kind == LeafKind::Unit {
                        quote! { ::abs_denco::message::ValueRef::Null }
                    } else {
                        leaf_payload_from_ref_(kind, quote! { #binding })
                    };
                    element_arms.push(quote! {
                        #element_index => {
                            #bindings
                            self.state_ = #state_ident::TupleValue(#variant_index, #element_index + 1usize);
                            ::abs_denco::message::EncodeAction::WriteValue {
                                kind: #kind_tokens,
                                value: #value_expr,
                            }
                        }
                    });
                }
                let _ = arity;
                tuple_arms.push(quote! {
                    #variant_index => {
                        #bindings
                        match __offset {
                            #(#element_arms)*
                            _ => {
                                self.state_ = #state_ident::UnionEnd;
                                ::abs_denco::message::EncodeAction::WriteSeqEnd
                            }
                        }
                    }
                });
            }
            VariantShape::Struct(struct_schema) => {
                let fields = &struct_schema.fields;
                let field_count = fields.len();
                let count_exprs: Vec<TokenStream2> = fields
                    .iter()
                    .map(|field| {
                        let binding = format_ident!("__f{}", field.index);
                        let present = present_expr_for_binding_(field, &binding);
                        quote! { if #present { __count += 1usize; } }
                    })
                    .collect();
                let scan_checks: Vec<TokenStream2> = fields
                    .iter()
                    .map(|field| {
                        let field_index = field.index;
                        let binding = format_ident!("__f{}", field_index);
                        let present = present_expr_for_binding_(field, &binding);
                        quote! {
                            if __field_index == #field_index {
                                if #present {
                                    break;
                                }
                                __field_index += 1usize;
                                continue;
                            }
                        }
                    })
                    .collect();
                payload_arms.push(quote! {
                    #variant_index => {
                        #bindings
                        let mut __count = 0usize;
                        #(#count_exprs)*
                        self.state_ = #state_ident::Fields(#variant_index, 0usize);
                        ::abs_denco::message::EncodeAction::WriteStructBegin {
                            count: __count,
                            key_width: __tag_width,
                        }
                    }
                });
                let mut dispatch_arms: Vec<TokenStream2> = Vec::new();
                for field in fields {
                    if field.presence == Presence::Skipped {
                        continue;
                    }
                    let field_index = field.index;
                    let kind_tokens = field_kind_tokens_(field);
                    let field_name = field.name.as_str();
                    let field_tag = field.tag;
                    let field_ref = quote! {
                        ::abs_denco::message::FieldRef {
                            index: #field_index,
                            name: #field_name,
                            tag: #field_tag,
                        }
                    };
                    let binding = format_ident!("__f{}", field_index);
                    match field.wire {
                        WireShape::Leaf(kind) => {
                            let value_expr = leaf_payload_from_ref_(kind, quote! { #binding });
                            dispatch_arms.push(quote! {
                                #field_index => {
                                    self.state_ = #state_ident::Fields(#variant_index, #field_index + 1usize);
                                    ::abs_denco::message::EncodeAction::WriteField {
                                        field: #field_ref,
                                        key_width: __tag_width,
                                        kind: #kind_tokens,
                                        value: #value_expr,
                                    }
                                }
                            });
                        }
                        WireShape::VecLeaf {
                            kind,
                            elem_optional,
                        } => {
                            let kind_tokens_vec = kind.token_kind();
                            dispatch_arms.push(quote! {
                                #field_index => {
                                    self.state_ = #state_ident::FieldBegin(#variant_index, #field_index);
                                    ::abs_denco::message::EncodeAction::WriteFieldBegin {
                                        field: #field_ref,
                                        key_width: __tag_width,
                                    }
                                }
                            });
                            let begin_body = if field.presence == Presence::Optional {
                                quote! {
                                    #bindings
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__vec) => {
                                            let __len = __vec.len();
                                            self.state_ = #state_ident::FieldSeq(#variant_index, #field_index, 0usize);
                                            ::abs_denco::message::EncodeAction::WriteSeqBegin { count: __len }
                                        }
                                        ::core::option::Option::None => {
                                            self.state_ = #state_ident::FieldEnd(#variant_index, #field_index);
                                            ::abs_denco::message::EncodeAction::WriteValue {
                                                kind: #kind_tokens_vec,
                                                value: ::abs_denco::message::ValueRef::Null,
                                            }
                                        }
                                    }
                                }
                            } else {
                                quote! {
                                    #bindings
                                    let __len = #binding.len();
                                    self.state_ = #state_ident::FieldSeq(#variant_index, #field_index, 0usize);
                                    ::abs_denco::message::EncodeAction::WriteSeqBegin { count: __len }
                                }
                            };
                            field_begin_arms.push(quote! {
                                (#variant_index, #field_index) => { #begin_body }
                            });
                            let vec_access = if field.presence == Presence::Optional {
                                quote! {
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__vec) => __vec,
                                        ::core::option::Option::None => {
                                            return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                                        }
                                    }
                                }
                            } else {
                                quote! { #binding }
                            };
                            let element =
                                enum_seq_element_expr_(kind, elem_optional, quote! { __elem });
                            field_seq_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    #bindings
                                    let __vec = #vec_access;
                                    if __field_offset < __vec.len() {
                                        let __elem = &__vec[__field_offset];
                                        self.state_ = #state_ident::FieldSeq(
                                            #variant_index,
                                            #field_index,
                                            __field_offset + 1usize,
                                        );
                                        ::abs_denco::message::EncodeAction::WriteValue {
                                            kind: #kind_tokens_vec,
                                            value: #element,
                                        }
                                    } else {
                                        self.state_ = #state_ident::FieldEnd(#variant_index, #field_index);
                                        ::abs_denco::message::EncodeAction::WriteSeqEnd
                                    }
                                }
                            });
                            field_end_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    #bindings
                                    self.state_ = #state_ident::Fields(#variant_index, #field_index + 1usize);
                                    ::abs_denco::message::EncodeAction::WriteFieldEnd
                                }
                            });
                        }
                        WireShape::UserType => {
                            return Err(Error::new_spanned(
                                ident,
                                "denco derive 暂不支持 struct variant 字段为嵌套用户类型（阶段 D-③ 实现）",
                            ));
                        }
                    }
                }
                fields_arms.push(quote! {
                    #variant_index => {
                        #bindings
                        let mut __field_index = __cursor;
                        loop {
                            if __field_index >= #field_count {
                                self.state_ = #state_ident::UnionEnd;
                                return ::abs_denco::message::EncodeAction::WriteStructEnd;
                            }
                            #(#scan_checks)*
                            __field_index += 1usize;
                        }
                        match __field_index {
                            #(#dispatch_arms)*
                            _ => {
                                self.state_ = #state_ident::UnionEnd;
                                ::abs_denco::message::EncodeAction::WriteStructEnd
                            }
                        }
                    }
                });
            }
        }
    }

    Ok(quote! {
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum #state_ident {
            Start,
            VariantTag(usize),
            Payload(usize),
            PayloadSeq(usize, usize),
            TupleValue(usize, usize),
            Fields(usize, usize),
            FieldBegin(usize, usize),
            FieldSeq(usize, usize, usize),
            FieldEnd(usize, usize),
            UnionEnd,
            Done,
        }

        #[allow(non_camel_case_types)]
        struct #encoder_ident<'v> {
            value_: &'v #ident,
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            variant_: usize,
        }

        impl<'v> #encoder_ident<'v> {
            fn new_(
                __value: &'v #ident,
                config: ::abs_denco::message::MessageConfig,
            ) -> Self {
                let __variant = match __value {
                    #(#variant_index_arms)*
                };
                #encoder_ident {
                    value_: __value,
                    config_: config,
                    state_: #state_ident::Start,
                    variant_: __variant,
                }
            }
        }

        #[automatically_derived]
        impl<'v> ::abs_denco::message::TrMessageEncoder<'v> for #encoder_ident<'v> {
            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                use ::abs_denco::message::EncodeAction;
                let __value = self.value_;
                let __tag_width =
                    <Self as ::abs_denco::message::TrMessageEncoder<'v>>::TAG_WIDTH;
                match self.state_ {
                    #state_ident::Start => {
                        self.state_ = #state_ident::VariantTag(self.variant_);
                        EncodeAction::WriteSeqBegin { count: 2usize }
                    }
                    #state_ident::VariantTag(__variant) => match __variant {
                        #(#variant_tag_arms)*
                        _ => EncodeAction::Done,
                    },
                    #state_ident::Payload(__variant) => match __variant {
                        #(#payload_arms)*
                        _ => EncodeAction::Done,
                    },
                    #state_ident::PayloadSeq(__variant, __offset) => match __variant {
                        #(#payload_seq_arms)*
                        _ => EncodeAction::Done,
                    },
                    #state_ident::TupleValue(__variant, __offset) => match __variant {
                        #(#tuple_arms)*
                        _ => EncodeAction::Done,
                    },
                    #state_ident::Fields(__variant, __cursor) => match __variant {
                        #(#fields_arms)*
                        _ => EncodeAction::Done,
                    },
                    #state_ident::FieldBegin(__variant, __field) => {
                        match (__variant, __field) {
                            #(#field_begin_arms)*
                            _ => EncodeAction::Done,
                        }
                    }
                    #state_ident::FieldSeq(__variant, __field, __field_offset) => {
                        match (__variant, __field) {
                            #(#field_seq_arms)*
                            _ => EncodeAction::Done,
                        }
                    }
                    #state_ident::FieldEnd(__variant, __field) => {
                        match (__variant, __field) {
                            #(#field_end_arms)*
                            _ => EncodeAction::Done,
                        }
                    }
                    #state_ident::UnionEnd => {
                        self.state_ = #state_ident::Done;
                        EncodeAction::WriteSeqEnd
                    }
                    #state_ident::Done => EncodeAction::Done,
                }
            }

            fn ack(&mut self, _ack: ::abs_denco::message::EncodeAck) {}
        }

        impl #ident {
            /// 构造借用 `self` 的格式无关编码 generator。
            ///
            /// `config` 为复合层消息策略（`Option` 表示决定 `None` 字段是否
            /// 省略；编码侧由 generator 执行）。
            #[automatically_derived]
            pub fn #encoder_name(
                &self,
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageEncoder<'_> {
                #encoder_ident::new_(self, *config)
            }
        }
    })
}

/// 生成 enum payload 序列元素（newtype Vec / struct variant 的 Vec 字段）的
/// `ValueRef` 表达式；`reference` 是元素引用表达式。
fn enum_seq_element_expr_(
    kind: LeafKind,
    elem_optional: bool,
    reference: TokenStream2,
) -> TokenStream2 {
    if kind == LeafKind::Unit {
        return quote! { ::abs_denco::message::ValueRef::Null };
    }
    if elem_optional {
        let payload_expr = leaf_payload_from_ref_(kind, quote! { __inner });
        return quote! {
            match #reference {
                ::core::option::Option::Some(__inner) => #payload_expr,
                ::core::option::Option::None => ::abs_denco::message::ValueRef::Null,
            }
        };
    }
    leaf_payload_from_ref_(kind, reference)
}

/// 校验 enum payload 是否落在阶段 D-② 支持范围。
fn validate_variant_payload_encode_(variant: &VariantSchema) -> Result<()> {
    match &variant.shape {
        VariantShape::Unit => Ok(()),
        VariantShape::Newtype(element) => match element.wire {
            WireShape::Leaf(_) | WireShape::VecLeaf { .. } => Ok(()),
            WireShape::UserType => Err(Error::new_spanned(
                &element.ty,
                "denco derive 暂不支持 enum payload 为嵌套用户类型（阶段 D-③ 实现）",
            )),
        },
        VariantShape::Tuple(elements) => {
            for element in elements {
                if !matches!(element.wire, WireShape::Leaf(_)) {
                    return Err(Error::new_spanned(
                        &element.ty,
                        "denco derive 暂不支持 tuple variant 元素为非 leaf（阶段 D-③ 实现）",
                    ));
                }
            }
            Ok(())
        }
        VariantShape::Struct(struct_schema) => {
            for field in &struct_schema.fields {
                if field.wire == WireShape::UserType {
                    return Err(Error::new_spanned(
                        &field.ty,
                        "denco derive 暂不支持 struct variant 字段为嵌套用户类型（阶段 D-③ 实现）",
                    ));
                }
            }
            Ok(())
        }
    }
}
