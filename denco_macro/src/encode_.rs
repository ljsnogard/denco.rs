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
//! 嵌套子机路由（阶段 D-③）。本文件先落地阶段 D-①：具名 struct 的
//! leaf / leaf 序列 / leaf Option 字段。

use zyn::{
    proc_macro2::{Ident, TokenStream as TokenStream2},
    quote::{format_ident, quote},
    syn::{Error, Result},
};

use crate::schema_::{
    FieldSchema, LeafKind, Presence, StructSchema, TypeSchema, TypeShape, WireShape,
};

/// 生成编码侧代码（trait impl + inherent 入口）。
pub(crate) fn expand_encode_(schema: &TypeSchema) -> Result<TokenStream2> {
    match &schema.shape {
        TypeShape::Struct(struct_schema) => expand_struct_encode_(schema, struct_schema),
        TypeShape::Enum(_) => Err(Error::new_spanned(
            &schema.ident,
            "denco derive 暂不支持 enum（阶段 D-② 实现）",
        )),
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
