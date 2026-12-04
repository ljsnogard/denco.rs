//! derive 解码侧代码生成：为每个用户类型生成私有 parser 状态机与
//! `denco_decoder` 入口。
//!
//! 生成物形状（方案 A，见 `dev-notes/2026-12-05-derive-user-entry.md`）：
//!
//! - 私有 `__DencoDecode{Type}` 实现 `TrMessageDecoder<Output = {Type}>`；
//! - 用户类型上生成 inherent
//!   `pub fn denco_decoder(&MessageConfig) -> impl TrMessageDecoder<Output = Self>`。
//!
//! 已落地阶段 D-①（具名 struct 的 leaf / leaf 序列 / leaf Option 字段）与
//! 阶段 D-②（enum 的 unit / newtype / tuple / struct 四种 variant）。嵌套用户
//! 类型（阶段 D-③）在后续扩展。

use zyn::{
    proc_macro2::TokenStream as TokenStream2,
    quote::{format_ident, quote},
    syn::{Error, Result},
};

use crate::schema_::{
    EnumSchema, FieldSchema, LeafKind, Presence, StructSchema, TypeSchema, TypeShape,
    VariantSchema, VariantShape, WireShape,
};

/// 生成解码侧代码（trait impl + inherent 入口）。
pub(crate) fn expand_decode_(schema: &TypeSchema) -> Result<TokenStream2> {
    match &schema.shape {
        TypeShape::Struct(struct_schema) => expand_struct_decode_(schema, struct_schema),
        TypeShape::Enum(enum_schema) => expand_enum_decode_(schema, enum_schema),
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
    for field in fields {
        if field.wire == WireShape::UserType {
            return Err(Error::new_spanned(
                &field.ty,
                "denco derive 暂不支持嵌套用户类型字段（阶段 D-③ 实现）",
            ));
        }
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// enum（阶段 D-②）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成 enum 的 parser 状态机与 `denco_decoder` 入口。
fn expand_enum_decode_(schema: &TypeSchema, enum_schema: &EnumSchema) -> Result<TokenStream2> {
    let ident = &schema.ident;
    let decoder_ident = format_ident!("__DencoDecode{}", ident);
    let state_ident = format_ident!("__DencoDecode{}State", ident);
    let tag_width = schema.tag_width.tokens();
    let decoder_name = &schema.decoder_name;
    let variant_name_fn_ident = format_ident!("__denco_decode_match_variant_{}", ident);
    let variants = &enum_schema.variants;
    for variant in variants {
        validate_variant_payload_decode_(variant)?;
    }

    let mut slot_decls: Vec<TokenStream2> = Vec::new();
    let mut slot_inits: Vec<TokenStream2> = Vec::new();
    let mut variant_name_checks: Vec<TokenStream2> = Vec::new();
    let mut variant_tag_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_value_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_seq_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_seq_value_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_seq_end_arms: Vec<TokenStream2> = Vec::new();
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
    let mut union_arm_used = false;

    for (variant_index, variant) in variants.iter().enumerate() {
        let variant_ident = &variant.ident;
        let variant_tag = variant.tag;
        let mut names = vec![variant.name.clone()];
        names.extend(variant.aliases.iter().cloned());
        let mut name_checks: Vec<TokenStream2> = Vec::new();
        for alias in names {
            name_checks.push(quote! {
                if __name == #alias {
                    return ::core::option::Option::Some(#variant_index);
                }
            });
        }
        variant_name_checks.extend(name_checks);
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
                        ::core::result::Result::Ok(DecodeAction::NeedSeqEnd)
                    }
                });
                union_arm_used = true;
            }
            VariantShape::Newtype(element) => {
                let element_ty = &element.ty;
                let slot = format_ident!("__slot_newtype_{}_", variant_index);
                slot_decls.push(quote! {
                    #slot: ::core::option::Option<#element_ty>,
                });
                slot_inits.push(quote! {
                    #slot: ::core::option::Option::None,
                });
                match element.wire {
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
                        let store = build_leaf_store_(kind, &slot, false);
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
                                ::core::result::Result::Ok(DecodeAction::NeedSeqEnd)
                            }
                        });
                    }
                    WireShape::VecLeaf {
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
                        payload_seq_begin_arms.push(quote! {
                            #variant_index => {
                                self.#slot = ::core::option::Option::Some(
                                    ::core::default::Default::default(),
                                );
                                self.state_ = #state_ident::PayloadSeqElem(#variant_index);
                                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                    kind: #kind_tokens,
                                    allow_null: #elem_optional,
                                })
                            }
                        });
                        let element_expr = build_element_expr_(kind, elem_optional);
                        payload_seq_value_arms.push(quote! {
                            #variant_index => {
                                if kind != #kind_tokens {
                                    return ::core::result::Result::Err(TrMessageError::WrongType);
                                }
                                #element_expr
                                match self.#slot.as_mut() {
                                    ::core::option::Option::Some(__vec) => __vec.push(__element),
                                    ::core::option::Option::None => {
                                        return ::core::result::Result::Err(
                                            TrMessageError::UnexpectedToken,
                                        );
                                    }
                                }
                                ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                    kind: #kind_tokens,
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
                                ::core::result::Result::Ok(DecodeAction::NeedSeqEnd)
                            }
                        });
                    }
                    WireShape::UserType => {
                        return Err(Error::new_spanned(
                            ident,
                            "denco derive 暂不支持 enum payload 为嵌套用户类型（阶段 D-③ 实现）",
                        ));
                    }
                }
                union_arm_used = true;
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
                payload_begin_arms.push(quote! {
                    #variant_index => {
                        self.state_ = #state_ident::TupleBegin(#variant_index);
                        ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                    }
                });
                let first = &elements[0];
                let first_kind = match first.wire {
                    WireShape::Leaf(kind) => kind.token_kind(),
                    _ => {
                        return Err(Error::new_spanned(
                            ident,
                            "denco derive 暂不支持 tuple variant 元素为非 leaf（阶段 D-③ 实现）",
                        ));
                    }
                };
                let mut element_arms: Vec<TokenStream2> = Vec::new();
                for (element_index, element) in elements.iter().enumerate() {
                    let slot = format_ident!("__slot_tuple_{}_{}_", variant_index, element_index);
                    let kind = match element.wire {
                        WireShape::Leaf(kind) => kind,
                        _ => {
                            return Err(Error::new_spanned(
                                ident,
                                "denco derive 暂不支持 tuple variant 元素为非 leaf（阶段 D-③ 实现）",
                            ));
                        }
                    };
                    let kind_tokens = kind.token_kind();
                    let store = build_leaf_store_(kind, &slot, false);
                    if element_index + 1usize < arity {
                        let next = &elements[element_index + 1usize];
                        let next_kind = match next.wire {
                            WireShape::Leaf(kind) => kind.token_kind(),
                            _ => {
                                return Err(Error::new_spanned(
                                    ident,
                                    "denco derive 暂不支持 tuple variant 元素为非 leaf（阶段 D-③ 实现）",
                                ));
                            }
                        };
                        element_arms.push(quote! {
                            #element_index => {
                                if kind != #kind_tokens {
                                    return ::core::result::Result::Err(TrMessageError::WrongType);
                                }
                                #store
                                self.state_ = #state_ident::TupleValue(#variant_index, #element_index + 1usize);
                                ::core::result::Result::Ok(DecodeAction::NeedValue {
                                    kind: #next_kind,
                                })
                            }
                        });
                    } else {
                        let mut takes: Vec<TokenStream2> = Vec::new();
                        for (take_index, take_element) in elements.iter().enumerate() {
                            let take_slot =
                                format_ident!("__slot_tuple_{}_{}_", variant_index, take_index);
                            let take_ty = &take_element.ty;
                            let _ = take_ty;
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
                        element_arms.push(quote! {
                            #element_index => {
                                if kind != #kind_tokens {
                                    return ::core::result::Result::Err(TrMessageError::WrongType);
                                }
                                #store
                                self.output_ = ::core::option::Option::Some(
                                    #ident::#variant_ident(#(#takes)*),
                                );
                                self.state_ = #state_ident::UnionEnd;
                                ::core::result::Result::Ok(DecodeAction::NeedSeqEnd)
                            }
                        });
                    }
                }
                tuple_begin_arms.push(quote! {
                    #variant_index => {
                        if let ::core::option::Option::Some(__count) = count
                            && __count != #arity
                        {
                            return ::core::result::Result::Err(TrMessageError::CountMismatch);
                        }
                        self.state_ = #state_ident::TupleValue(#variant_index, 0usize);
                        ::core::result::Result::Ok(DecodeAction::NeedValue {
                            kind: #first_kind,
                        })
                    }
                });
                tuple_value_arms.push(quote! {
                    #variant_index => match __offset {
                        #(#element_arms)*
                        _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                    },
                });
                union_arm_used = true;
            }
            VariantShape::Struct(struct_schema) => {
                let match_fn = format_ident!(
                    "__denco_decode_match_struct_variant_{}_{}",
                    ident,
                    variant_index
                );
                struct_field_fns.push(build_variant_match_fn_(match_fn.clone(), struct_schema));
                let fields = &struct_schema.fields;
                for (field_index, field) in fields.iter().enumerate() {
                    if field.presence == Presence::Skipped {
                        continue;
                    }
                    let slot = format_ident!("__slot_struct_{}_{}_", variant_index, field_index);
                    let field_ty = &field.ty;
                    slot_decls.push(quote! {
                        #slot: ::core::option::Option<#field_ty>,
                    });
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
                    match field.wire {
                        WireShape::Leaf(kind) => {
                            let kind_tokens = kind.token_kind();
                            field_dispatch.push(quote! {
                                #field_index => {
                                    self.state_ = #state_ident::StructValue(#variant_index, #field_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedValue {
                                        kind: #kind_tokens,
                                    })
                                }
                            });
                            let store = build_leaf_store_(
                                kind,
                                &slot,
                                field.presence == Presence::Optional,
                            );
                            struct_value_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(TrMessageError::WrongType);
                                    }
                                    #store
                                    self.state_ = #state_ident::StructFields(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                                }
                            });
                        }
                        WireShape::VecLeaf {
                            kind,
                            elem_optional,
                        } => {
                            let kind_tokens = kind.token_kind();
                            let optional = field.presence == Presence::Optional;
                            if optional {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ = #state_ident::StructSeqBeginOrNull(#variant_index, #field_index);
                                        ::core::result::Result::Ok(DecodeAction::NeedSeqBeginOrNull)
                                    }
                                });
                            } else {
                                field_dispatch.push(quote! {
                                    #field_index => {
                                        self.state_ = #state_ident::StructSeqBegin(#variant_index, #field_index);
                                        ::core::result::Result::Ok(DecodeAction::NeedSeqBegin)
                                    }
                                });
                            }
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
                            struct_seq_begin_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    #alloc
                                    self.state_ = #state_ident::StructSeqElem(#variant_index, #field_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedElemOrEnd {
                                        kind: #kind_tokens,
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
                                        self.state_ = #state_ident::StructFields(#variant_index);
                                        ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
                                    }
                                });
                            }
                            let element_expr = build_element_expr_(kind, elem_optional);
                            let push_pattern = if optional {
                                quote! { ::core::option::Option::Some(::core::option::Option::Some(__vec)) }
                            } else {
                                quote! { ::core::option::Option::Some(__vec) }
                            };
                            struct_seq_value_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    if kind != #kind_tokens {
                                        return ::core::result::Result::Err(TrMessageError::WrongType);
                                    }
                                    #element_expr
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
                            struct_seq_end_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    self.state_ = #state_ident::StructFields(#variant_index);
                                    ::core::result::Result::Ok(DecodeAction::NeedFieldOrEnd)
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
                struct_field_arms.push(quote! {
                    #variant_index => {
                        let Some(__field) = #match_fn(__key) else {
                            return match self.config_.unknown {
                                UnknownPolicy::Skip => ::core::result::Result::Ok(DecodeAction::SkipValue),
                                UnknownPolicy::Error => ::core::result::Result::Err(
                                    TrMessageError::UnknownField,
                                ),
                            };
                        };
                        if self.seen_ & (1u64 << __field) != 0u64 {
                            match self.config_.duplicate {
                                DuplicatePolicy::Error => {
                                    return ::core::result::Result::Err(TrMessageError::DuplicateField);
                                }
                                DuplicatePolicy::First => {
                                    return ::core::result::Result::Ok(DecodeAction::SkipValue);
                                }
                                DuplicatePolicy::Last => {}
                            }
                        }
                        if self.config_.order == OrderPolicy::Fixed
                            && let ::core::option::Option::Some(__last) = self.last_index_
                            && __field <= __last
                        {
                            return ::core::result::Result::Err(TrMessageError::OrderViolation);
                        }
                        self.last_index_ = ::core::option::Option::Some(__field);
                        self.seen_ |= 1u64 << __field;
                        match __field {
                            #(#field_dispatch)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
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
                        ::core::result::Result::Ok(DecodeAction::NeedSeqEnd)
                    }
                });
                union_arm_used = true;
            }
        }
    }
    let _ = union_arm_used;

    Ok(quote! {
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum #state_ident {
            Start,
            Variant,
            PayloadValue(usize),
            PayloadSeqBegin(usize),
            PayloadSeqElem(usize),
            TupleBegin(usize),
            TupleValue(usize, usize),
            StructBegin(usize),
            StructFields(usize),
            StructValue(usize, usize),
            StructSeqBegin(usize, usize),
            StructSeqBeginOrNull(usize, usize),
            StructSeqElem(usize, usize),
            UnionEnd,
            Done,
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
                    DecodeAction, DuplicatePolicy, FieldKey, OrderPolicy, TokenEvent,
                    TrMessageError, UnknownPolicy,
                };
                match (self.state_, __event) {
                    (#state_ident::Start, TokenEvent::SeqBegin { count }) => {
                        if let ::core::option::Option::Some(__count) = count
                            && __count != 2usize
                        {
                            return ::core::result::Result::Err(TrMessageError::CountMismatch);
                        }
                        self.state_ = #state_ident::Variant;
                        ::core::result::Result::Ok(DecodeAction::NeedVariantTag {
                            tag_width: #tag_width,
                        })
                    }
                    (#state_ident::Variant, TokenEvent::VariantName(__name)) => {
                        let __variant = match #variant_name_fn_ident(__name) {
                            ::core::option::Option::Some(__variant) => __variant,
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(TrMessageError::UnknownVariant);
                            }
                        };
                        match __variant {
                            #(#payload_begin_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnknownVariant),
                        }
                    }
                    (#state_ident::Variant, TokenEvent::VariantTag(__tag)) => {
                        let __variant = if false {
                            0usize
                        }
                        #(#variant_tag_arms)*
                        else {
                            return ::core::result::Result::Err(TrMessageError::UnknownVariant);
                        };
                        match __variant {
                            #(#payload_begin_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnknownVariant),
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
                    (#state_ident::TupleBegin(__variant), TokenEvent::SeqBegin { count }) => {
                        match __variant {
                            #(#tuple_begin_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::TupleValue(__variant, __offset), TokenEvent::Value { kind, value }) => {
                        match __variant {
                            #(#tuple_value_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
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
                    ) => {
                        match (__variant, __field) {
                            #(#struct_value_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::StructSeqBegin(__variant, __field)
                        | #state_ident::StructSeqBeginOrNull(__variant, __field),
                        TokenEvent::SeqBegin { .. },
                    ) => {
                        match (__variant, __field) {
                            #(#struct_seq_begin_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::StructSeqBeginOrNull(__variant, __field),
                        TokenEvent::Null,
                    ) => {
                        match (__variant, __field) {
                            #(#struct_seq_null_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::StructSeqElem(__variant, __field),
                        TokenEvent::Value { kind, value },
                    ) => {
                        match (__variant, __field) {
                            #(#struct_seq_value_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (
                        #state_ident::StructSeqElem(__variant, __field),
                        TokenEvent::SeqEnd,
                    ) => {
                        match (__variant, __field) {
                            #(#struct_seq_end_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::StructFields(__variant), TokenEvent::StructEnd) => {
                        match __variant {
                            #(#struct_end_arms)*
                            _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                        }
                    }
                    (#state_ident::UnionEnd, TokenEvent::SeqEnd) => {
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
                let _ = config;
                #decoder_ident::new_(*config)
            }
        }

        /// 按 schema 把 enum variant 名映射为 variant 下标。
        #[allow(non_snake_case)]
        fn #variant_name_fn_ident(__name: &str) -> ::core::option::Option<usize> {
            #(#variant_name_checks)*
            ::core::option::Option::None
        }
        #(#struct_field_fns)*
    })
}

/// 校验 enum payload 是否落在阶段 D-② 支持范围（leaf/Vec<leaf>/struct 字段）。
fn validate_variant_payload_decode_(variant: &VariantSchema) -> Result<()> {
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
            if struct_schema.fields.len() > 64usize {
                return Err(Error::new_spanned(
                    &variant.ident,
                    "denco derive 目前最多支持 64 个字段（seen 位图）",
                ));
            }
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

/// 生成枚举 payload 序列的元素转换语句（`value: ValueRef` → `__element`）。
fn build_element_expr_(kind: LeafKind, elem_optional: bool) -> TokenStream2 {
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
    if elem_optional {
        return quote! {
            let __element = match value {
                ::abs_denco::message::ValueRef::Null => ::core::option::Option::None,
                #variant(__payload) => {
                    ::core::option::Option::Some(::core::convert::Into::into(__payload))
                }
                _ => {
                    return ::core::result::Result::Err(TrMessageError::WrongType);
                }
            };
        };
    }
    quote! {
        let __element = match value {
            #variant(__payload) => ::core::convert::Into::into(__payload),
            _ => {
                return ::core::result::Result::Err(TrMessageError::WrongType);
            }
        };
    }
}

/// 生成 struct variant 的字段 key 匹配函数。
fn build_variant_match_fn_(
    fn_ident: zyn::proc_macro2::Ident,
    struct_schema: &StructSchema,
) -> TokenStream2 {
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
