//! derive 解码侧代码生成：为每个用户类型生成私有 parser 状态机与
//! `denco_decoder` 入口。
//!
//! 生成物形状（方案 A，见 `dev-notes/2026-12-05-derive-user-entry.md`）：
//!
//! - 私有 `__DencoDecode{Type}` 实现 `TrMessageDecoder<Output = {Type}>`；
//! - 用户类型上生成 inherent
//!   `pub fn denco_decoder(&MessageConfig) -> impl TrMessageDecoder<Output = Self>`。
//!
//! 本文件先落地阶段 D-①：具名 struct 的 leaf / leaf 序列 / leaf Option 字段；
//! enum 与嵌套用户类型在后续阶段扩展。

use zyn::{
    proc_macro2::TokenStream as TokenStream2,
    quote::{format_ident, quote},
    syn::{Error, Result},
};

use crate::schema_::{
    FieldSchema, LeafKind, Presence, StructSchema, TypeSchema, TypeShape, WireShape,
};

/// 生成解码侧代码（trait impl + inherent 入口）。
pub(crate) fn expand_decode_(schema: &TypeSchema) -> Result<TokenStream2> {
    match &schema.shape {
        TypeShape::Struct(struct_schema) => expand_struct_decode_(schema, struct_schema),
        TypeShape::Enum(_) => Err(Error::new_spanned(
            &schema.ident,
            "denco derive 暂不支持 enum（阶段 D-② 实现）",
        )),
    }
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
    let fields = &struct_schema.fields;
    let field_count = fields.len();
    if field_count > 64usize {
        return Err(Error::new_spanned(
            ident,
            "denco derive 目前最多支持 64 个字段（seen 位图）",
        ));
    }

    // 字段槽：skip 字段直接存默认值类型，其它字段统一 `Option<字段类型>`。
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

    let MatchArms {
        name: match_name_arms,
        tag: match_tag_arms,
        index: match_index_arms,
    } = build_match_arms_(fields);
    let field_dispatch_arms = build_field_dispatch_arms_(fields, &state_ident);
    let value_arms = build_value_arms_(fields, &slot_idents, &state_ident);
    let seq_begin_arms = build_seq_begin_arms_(fields, &slot_idents, &state_ident);
    let seq_null_arms = build_seq_null_arms_(fields, &slot_idents, &state_ident);
    let seq_value_arms = build_seq_value_arms_(fields, &slot_idents);
    let seq_end_arms = build_seq_end_arms_(fields, &state_ident);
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
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum #state_ident {
            Start,
            Fields,
            Value(usize),
            SeqBegin(usize),
            SeqBeginOrNull(usize),
            SeqElem(usize),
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
        struct #decoder_ident {
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            seen_: u64,
            last_index_: ::core::option::Option<usize>,
            output_: ::core::option::Option<#ident>,
            #(#slot_decls)*
        }

        impl #decoder_ident {
            fn new_(config: ::abs_denco::message::MessageConfig) -> Self {
                #decoder_ident {
                    config_: config,
                    state_: #state_ident::Start,
                    seen_: 0u64,
                    last_index_: ::core::option::Option::None,
                    output_: ::core::option::Option::None,
                    #(#slot_inits)*
                }
            }
        }

        #[automatically_derived]
        impl ::abs_denco::message::TrMessageDecoder for #decoder_ident {
            type Output = #ident;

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

            fn finish(mut self) -> ::core::result::Result<#ident, Self> {
                match self.output_.take() {
                    ::core::option::Option::Some(__output) => {
                        ::core::result::Result::Ok(__output)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }

        impl #ident {
            /// 构造格式无关的解码 parser。
            ///
            /// `config` 为复合层消息策略（顺序/未知/重复/Option 表示）。
            #[automatically_derived]
            pub fn #decoder_name(
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageDecoder<Output = Self> {
                #decoder_ident::new_(*config)
            }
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
    state_ident: &zyn::proc_macro2::Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let arm = match field.wire {
            WireShape::Leaf(kind) => {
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
            WireShape::VecLeaf {
                kind,
                elem_optional,
            } => {
                if field.presence == Presence::Optional {
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBeginOrNull(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                        }
                    }
                } else {
                    let _ = (kind, elem_optional);
                    quote! {
                        #field_index => {
                            self.state_ = #state_ident::SeqBegin(#field_index);
                            ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                        }
                    }
                }
            }
            WireShape::UserType => {
                quote! {
                    #field_index => {
                        ::core::result::Result::Err(TrMessageError::UnexpectedToken)
                    }
                }
            }
        };
        arms.push(arm);
    }
    arms
}

/// 生成叶子值解码分支：校验 kind、把 `ValueRef` 转成字段类型并落槽。
fn build_value_arms_(
    fields: &[FieldSchema],
    slot_idents: &[zyn::proc_macro2::Ident],
    state_ident: &zyn::proc_macro2::Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for (field, slot) in fields.iter().zip(slot_idents) {
        let WireShape::Leaf(kind) = field.wire else {
            continue;
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let kind_tokens = kind.token_kind();
        let optional = field.presence == Presence::Optional;
        let store = build_leaf_store_(kind, slot, optional);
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

/// 生成把 `value: ValueRef` 落进叶子槽的语句。
fn build_leaf_store_(
    kind: LeafKind,
    slot: &zyn::proc_macro2::Ident,
    optional: bool,
) -> TokenStream2 {
    let variant = kind.value_variant();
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
    if optional {
        return quote! {
            self.#slot = match value {
                ::abs_denco::message::ValueRef::Null => {
                    ::core::option::Option::Some(::core::option::Option::None)
                }
                #variant(__payload) => ::core::option::Option::Some(
                    ::core::option::Option::Some(::core::convert::Into::into(__payload)),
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
                ::core::option::Option::Some(::core::convert::Into::into(__payload))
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
        let WireShape::VecLeaf {
            kind,
            elem_optional,
        } = field.wire
        else {
            continue;
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let kind_tokens = kind.token_kind();
        let optional = field.presence == Presence::Optional;
        let alloc = if optional {
            quote! {
                self.#slot = ::core::option::Option::Some(
                    ::core::option::Option::Some(::core::default::Default::default()),
                );
            }
        } else {
            quote! {
                self.#slot = ::core::option::Option::Some(::core::default::Default::default());
            }
        };
        arms.push(quote! {
            #field_index => {
                #alloc
                self.state_ = #state_ident::SeqElem(#field_index);
                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                    kind: #kind_tokens,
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
        if !matches!(field.wire, WireShape::VecLeaf { .. }) || field.presence != Presence::Optional
        {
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
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for (field, slot) in fields.iter().zip(slot_idents) {
        let WireShape::VecLeaf {
            kind,
            elem_optional,
        } = field.wire
        else {
            continue;
        };
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let kind_tokens = kind.token_kind();
        let optional = field.presence == Presence::Optional;
        let variant = kind.value_variant();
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
                        ::core::convert::Into::into(__payload),
                    ),
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                };
            }
        } else {
            quote! {
                let __element = match value {
                    #variant(__payload) => ::core::convert::Into::into(__payload),
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::WrongType);
                    }
                };
            }
        };
        arms.push(quote! {
            #field_index => {
                if kind != #kind_tokens {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
                #element
                match self.#slot.as_mut() {
                    #push_pattern => __vec.push(__element),
                    _ => {
                        return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
                    }
                }
                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                    kind: #kind_tokens,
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
        if field.presence == Presence::Skipped || !matches!(field.wire, WireShape::VecLeaf { .. }) {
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
