//! derive 编码侧代码生成：为每个用户类型生成私有 generator 状态机与
//! `denco_encoder` 入口。
//!
//! 生成物形状（方案 A，见 `dev-notes/2026-12-05-derive-user-entry.md`）：
//!
//! - 私有 `__DencoEncode{Type}` 实现 `TrMessageEncoder<'v>`；
//! - 用户类型上生成 inherent
//!   `pub fn denco_encoder(&MessageConfig) -> impl TrMessageEncoder<'_>`。
//!
//! generator 是 eager cursor 状态机：发出动作时立即推进状态，`ack` 用于嵌套
//! 子机的动作回报路由。已落地阶段 D-①（具名 struct 的 leaf / leaf 序列 /
//! leaf Option 字段）、D-②（enum 四种 variant）与 D-③（嵌套用户类型的静态
//! 子机组合）。

use zyn::{
    proc_macro2::{Ident, TokenStream as TokenStream2},
    quote::{format_ident, quote},
    syn::{Error, Result, Type},
};

use crate::schema_::{
    self, EnumSchema, FieldSchema, LeafKind, Presence, StructSchema, TypeSchema, TypeShape,
    UntaggedSchema, VariantSchema, VariantShape,
};

/// 生成编码侧代码（trait impl + inherent 入口）。
pub(crate) fn expand_encode_(schema: &TypeSchema) -> Result<TokenStream2> {
    // 类型级 `encode_as` / `as`：整个类型直接转发给适配器（不生成字段 schema
    // 的 generator）；`TrEncode` impl 与 inherent `denco_encoder` 都转发。
    if schema.encode_adapter_.is_some() {
        return Ok(expand_adapter_encode_(schema));
    }
    if let Some(untagged) = &schema.untagged {
        return expand_untagged_encode_(schema, untagged);
    }
    match &schema.shape {
        TypeShape::Struct(struct_schema) => expand_struct_encode_(schema, struct_schema),
        TypeShape::Enum(enum_schema) => expand_enum_encode_(schema, enum_schema),
    }
}

/// 生成类型级编码适配器的转发入口与 `TrEncode` impl。
///
/// 不生成字段 schema 的 generator：inherent `denco_encoder`（含改名入口）与
/// `TrEncode` 都直接调用 `<Adapter as TrEncode<Self>>::encoder_with_ctx`。
/// 字段 schema 的派生结果（如 `TrHasTypeId`）不受影响。
fn expand_adapter_encode_(schema: &TypeSchema) -> TokenStream2 {
    let self_ty = schema.self_ty_tokens_();
    let encoder_name = &schema.encoder_name;
    let adapter = schema
        .encode_adapter_
        .as_ref()
        .expect("类型级编码适配器必须存在");
    let impl_params = schema.encode_impl_params_();
    let generics = if impl_params.is_empty() {
        quote! {}
    } else {
        quote! { <#(#impl_params),*> }
    };
    let user_generic_args = schema.generic_args_();
    let use_tokens = if user_generic_args.is_empty() {
        quote! { 'v }
    } else {
        quote! { 'v, #(#user_generic_args),* }
    };
    let entry_where = schema_::where_tokens_(&schema.user_where_predicates_());
    let tr_encode_impl = build_tr_encode_impl_(schema);
    quote! {
        impl #generics #self_ty
        #entry_where
        {
            /// 构造借用 `self` 的格式无关编码 generator（类型级适配器转发）。
            #[automatically_derived]
            pub fn #encoder_name<'v>(
                &'v self,
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageEncoder<'v, Value = Self>
                + use<#use_tokens>
            {
                <#adapter as ::abs_denco::message::TrEncode<#self_ty>>::encoder_with_ctx(
                    self,
                    *config,
                )
            }
        }

        #tr_encode_impl
    }
}

/// 生成 untagged enum 的 generator：直接 `WriteValue` 写出 variant payload，
/// 不写 enum 包裹 / variant 标识。
fn expand_untagged_encode_(schema: &TypeSchema, untagged: &UntaggedSchema) -> Result<TokenStream2> {
    let ident = &schema.ident;
    let encoder_ident = format_ident!("__DencoEncode{}", ident);
    let tag_width = schema.tag_width.tokens();
    let encoder_name = &schema.encoder_name;
    let self_ty = schema.self_ty_tokens_();
    let user_encode_params = schema.encode_impl_params_();
    let user_generic_args = schema.generic_args_();
    let use_tokens = if user_generic_args.is_empty() {
        quote! { 'v }
    } else {
        quote! { 'v, #(#user_generic_args),* }
    };
    let machine_where = schema_::where_tokens_(&schema.machine_where_predicates_());
    let entry_where = schema_::where_tokens_(&schema.user_where_predicates_());
    let tr_encode_impl = build_tr_encode_impl_(schema);

    let mut next_arms: Vec<TokenStream2> = Vec::new();
    for variant in &untagged.variants {
        let variant_ident = &variant.ident;
        match &variant.payload {
            None => {
                next_arms.push(quote! {
                    #ident::#variant_ident => {
                        ::abs_denco::message::EncodeAction::WriteValue {
                            kind: ::abs_denco::message::TokenKind::Unit,
                            value: ::abs_denco::message::EncodeValue::Null,
                        }
                    }
                });
            }
            Some(payload) if payload.kind == LeafKind::Unit => {
                next_arms.push(quote! {
                    #ident::#variant_ident(__payload) => {
                        let _ = __payload;
                        ::abs_denco::message::EncodeAction::WriteValue {
                            kind: ::abs_denco::message::TokenKind::Unit,
                            value: ::abs_denco::message::EncodeValue::Null,
                        }
                    }
                });
            }
            Some(payload) => {
                let kind = payload.kind;
                let kind_token = kind.token_kind();
                let value_token = kind.encode_value_variant_();
                let value_expr = match kind {
                    LeafKind::String => quote! { &**__payload },
                    LeafKind::Bytes => quote! { __payload.as_slice() },
                    _ => quote! { *__payload },
                };
                next_arms.push(quote! {
                    #ident::#variant_ident(__payload) => {
                        ::abs_denco::message::EncodeAction::WriteValue {
                            kind: #kind_token,
                            value: #value_token(#value_expr),
                        }
                    }
                });
            }
        }
    }

    Ok(quote! {
        #[allow(non_camel_case_types)]
        struct #encoder_ident<'v, #(#user_encode_params),*> #machine_where {
            value_: &'v #self_ty,
            done_: bool,
        }

        impl<'v, #(#user_encode_params),*> #encoder_ident<'v, #(#user_generic_args),*>
        #machine_where
        {
            #[allow(clippy::too_many_arguments)]
            fn new_(
                __value: &'v #self_ty,
                config: ::abs_denco::message::MessageConfig,
            ) -> Self {
                let _ = config;
                #encoder_ident {
                    value_: __value,
                    done_: false,
                }
            }
        }

        #[automatically_derived]
        impl<'v, #(#user_encode_params),*> ::abs_denco::message::TrMessageEncoder<'v>
            for #encoder_ident<'v, #(#user_generic_args),*>
        #machine_where
        {
            type Value = #self_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                use ::abs_denco::message::EncodeAction;
                if self.done_ {
                    return EncodeAction::Done;
                }
                self.done_ = true;
                match self.value_ {
                    #(#next_arms,)*
                }
            }

            fn ack(&mut self, __ack: ::abs_denco::message::EncodeAck) {
                let _ = __ack;
            }
        }

        impl<#(#user_encode_params),*> #self_ty
        #entry_where
        {
            /// 构造借用 `self` 的格式无关编码 generator。
            ///
            /// untagged enum 的 wire 就是 payload 本身，不写 enum 包裹或
            /// variant 标识。
            #[automatically_derived]
            pub fn #encoder_name<'v>(
                &'v self,
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageEncoder<'v, Value = Self> + use<#use_tokens> {
                #encoder_ident::new_(self, *config)
            }
        }

        #tr_encode_impl
    })
}

/// 字段是否写出的表达式；`__value` 是生成的 `&'v 用户类型` 局部变量，
/// `config` 是配置访问表达式（`new_` 里是参数，`next` 里是 `self.config_`）。
fn present_expr_(field: &FieldSchema, config: TokenStream2) -> TokenStream2 {
    match field.presence {
        Presence::Skipped => quote! { false },
        Presence::Required | Presence::Default => quote! { true },
        Presence::Optional => {
            // tuple struct 的字段是固定位置的序列元素：`None` 也必须写显式 null，
            // 不能按 `OptionRepr::Absent` 省略（否则后续元素错位）。
            if field.tuple_index_.is_some() {
                return quote! { true };
            }
            let field_member = field.member_tokens_();
            quote! {
                #config.option_repr == ::abs_denco::message::OptionRepr::Null
                    || __value.#field_member.is_some()
            }
        }
    }
}

/// 泛型委托字段的 `TrEncode` 约束。
fn delegate_encode_bounds_(schema: &TypeSchema) -> Vec<TokenStream2> {
    schema
        .delegate_types_()
        .into_iter()
        .map(|ty| quote! { #ty: ::abs_denco::message::TrEncode })
        .collect()
}

/// struct 的嵌套子 generator 槽信息。
struct StructChild {
    field_index: usize,
    /// 字段成员访问 tokens（具名字段为标识符，tuple struct 字段为下标）。
    field_member_: TokenStream2,
    slot_ident: Ident,
    generic_ident: Ident,
    /// 字段是否为 `Option<用户类型>`（`None` 在 `OptionRepr::Null` 下写 null）。
    optional: bool,
    /// 单值包装容器种类（`Box<T>` / `Rc<T>` / `Arc<T>`）。
    wrapper: Option<crate::schema_::WrapperKind>,
    /// 是否为泛型委托（`Wire::Delegate`）；字段成员的类型是类型参数 `B`。
    delegate: bool,
    /// 编码适配器类型（`as` / `encode_as`）；`Some` 表示不透明适配器子 generator。
    adapter_: Option<Type>,
    /// 字段声明类型（委托 / 适配器时就是字段类型本身）。
    user_ty: Type,
}

/// 收集 struct 的嵌套用户类型字段（Required / Default / `Option<用户类型>`）。
///
/// 带编码适配器的字段同样收集为不透明子 generator：编码器持有
/// `&'v FieldTy`（声明类型是 `Option<...>` 时也是整个 `&Option<T>`），由适配器
/// 决定值表示；`optional` 固定为 `false`，因为适配器 encoder 总能对 `&Option<T>`
/// 构造（`None` 时由适配器写显式 null）。
fn struct_children_(fields: &[FieldSchema]) -> Result<Vec<StructChild>> {
    let mut children = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        if let Some(adapter) = &field.adapter_.encode_ {
            let ordinal = children.len();
            children.push(StructChild {
                field_index: field.index,
                field_member_: field.member_tokens_(),
                slot_ident: format_ident!("__child_{}_", ordinal),
                generic_ident: format_ident!("__G{}", ordinal),
                optional: false,
                wrapper: None,
                delegate: false,
                adapter_: Some(adapter.clone()),
                user_ty: field.ty.clone(),
            });
            continue;
        }
        let delegate = field.node.is_delegate_();
        let wrapper = if delegate || field.node.is_user_() {
            None
        } else if let Some(container) = field.node.wrapper_user_parts_() {
            Some(container)
        } else {
            continue;
        };
        let ordinal = children.len();
        children.push(StructChild {
            field_index: field.index,
            field_member_: field.member_tokens_(),
            slot_ident: format_ident!("__child_{}_", ordinal),
            generic_ident: format_ident!("__G{}", ordinal),
            optional: field.presence == Presence::Optional,
            wrapper,
            delegate,
            adapter_: None,
            user_ty: field.ty.clone(),
        });
    }
    Ok(children)
}

/// struct 的 `Vec<用户类型>` 字段子 generator 槽信息。
struct StructVecChild {
    field_index: usize,
    slot_ident: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    factory_slot: Ident,
    /// 元素用户类型（子 generator 的 `Output` 关联类型）。
    user_ty: Type,
}

/// struct 的 `BTreeMap<K, 用户类型>` 字段的 map 用户类型 value 子 generator。
struct StructMapChild {
    field_index: usize,
    slot_ident: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    factory_slot: Ident,
    user_ty: Type,
}

/// 收集 struct 的自由 map 用户类型 value 字段。
fn struct_map_children_(fields: &[FieldSchema]) -> Vec<StructMapChild> {
    let mut children = Vec::new();
    for field in fields {
        if field.node.map_user_parts_().is_none()
            || field.presence == Presence::Skipped
            || field.adapter_.encode_.is_some()
        {
            continue;
        }
        let ordinal = children.len();
        children.push(StructMapChild {
            field_index: field.index,
            slot_ident: format_ident!("__child_map_{}_", ordinal),
            generic_ident: format_ident!("__GM{}", ordinal),
            factory_generic_ident: format_ident!("__GMF{}", ordinal),
            factory_slot: format_ident!("__child_map_factory_{}_", ordinal),
            user_ty: crate::schema_::map_value_ty_(&field.ty),
        });
    }
    children
}

/// struct 的 `Vec<map>` / `Vec<Option<map>>` 字段编码信息。
struct StructVecMapChild {
    field_index: usize,
    /// 用户类型 value 子 generator（leaf value 为 `None`）。
    user: Option<StructVecMapUser>,
}

/// `Vec<map>` 字段的用户类型 value 子 generator 槽。
struct StructVecMapUser {
    slot_ident: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    factory_slot: Ident,
    user_ty: Type,
}

/// 收集 struct 的 `Vec<map>` / `Vec<Option<map>>` 字段。
fn struct_vec_map_children_(fields: &[FieldSchema]) -> Vec<StructVecMapChild> {
    let mut children = Vec::new();
    for field in fields {
        let Some((_, _, map_node)) = field.node.seq_map_parts_() else {
            continue;
        };
        if field.presence == Presence::Skipped || field.adapter_.encode_.is_some() {
            continue;
        }
        let ordinal = children.len();
        // 元素可能是 `Option<map>`：先取序列元素类型，再剥掉元素位置的 Option
        // 得到 map 类型本身（map 槽与子机都按内层 map 类型工作）。
        let elem_ty = crate::schema_::sequence_elem_ty_(&field.ty);
        let elem_map_ty = crate::schema_::strip_option_ty_(&elem_ty).clone();
        let user = if map_node.map_user_parts_().is_some() {
            Some(StructVecMapUser {
                slot_ident: format_ident!("__child_vec_map_{}_", ordinal),
                generic_ident: format_ident!("__CVM{}", ordinal),
                factory_generic_ident: format_ident!("__CVMF{}", ordinal),
                factory_slot: format_ident!("__child_vec_map_factory_{}_", ordinal),
                user_ty: crate::schema_::map_value_ty_(&elem_map_ty),
            })
        } else {
            None
        };
        children.push(StructVecMapChild {
            field_index: field.index,
            user,
        });
    }
    children
}

/// 嵌套内联序列 / map 内联序列的内层用户类型子 generator 槽。
struct StructNestedUser {
    slot_ident: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    factory_slot: Ident,
    user_ty: Type,
}

/// struct 的嵌套内联序列字段（`Vec<Vec<T>>` / `Vec<Option<Vec<T>>>` 等，内层
/// 容器与内层元素 `Option` 均已参数化）generator 信息。
struct StructNestedChild {
    field_index: usize,
    /// 内层用户类型元素的子 generator（leaf 内层为 `None`）。
    user: Option<StructNestedUser>,
}

/// 收集 struct 的嵌套内联序列字段。
fn struct_nested_children_(fields: &[FieldSchema]) -> Vec<StructNestedChild> {
    let mut out = Vec::new();
    for field in fields {
        let Some((_, inner)) = field.node.seq_nested_parts_() else {
            continue;
        };
        if field.presence == Presence::Skipped || field.adapter_.encode_.is_some() {
            continue;
        }
        let ordinal = out.len();
        let inner_user = inner.seq_parts_().is_some_and(|(_, elem)| elem.is_user_());
        let user = nested_user_slot_(
            field,
            inner_user,
            crate::schema_::nested_seq_inner_elem_ty_(&field.ty),
            ordinal,
            "__GN",
            "__GNF",
        );
        out.push(StructNestedChild {
            field_index: field.index,
            user,
        });
    }
    out
}

/// struct 的 map 内联序列字段（`BTreeMap<K, Vec<T>>` 等，内层容器与内层元素
/// `Option` 均已参数化）generator 信息。
struct StructMapNestedChild {
    field_index: usize,
    /// 内层用户类型元素的子 generator。
    user: Option<StructNestedUser>,
}

/// 收集 struct 的 map 内联序列字段。
fn struct_map_nested_children_(fields: &[FieldSchema]) -> Vec<StructMapNestedChild> {
    let mut out = Vec::new();
    for field in fields {
        let Some((_, _, inner)) = field.node.map_nested_parts_() else {
            continue;
        };
        if field.presence == Presence::Skipped || field.adapter_.encode_.is_some() {
            continue;
        }
        let ordinal = out.len();
        let inner_user = inner.seq_parts_().is_some_and(|(_, elem)| elem.is_user_());
        let user = nested_user_slot_(
            field,
            inner_user,
            crate::schema_::map_nested_inner_elem_ty_(&field.ty),
            ordinal,
            "__GMN",
            "__GMNF",
        );
        out.push(StructMapNestedChild {
            field_index: field.index,
            user,
        });
    }
    out
}

/// 内层用户类型元素的子 generator 槽（leaf 内层返回 `None`）。
fn nested_user_slot_(
    field: &FieldSchema,
    inner_user: bool,
    user_ty: Type,
    ordinal: usize,
    generic_prefix: &str,
    factory_generic_prefix: &str,
) -> Option<StructNestedUser> {
    if !inner_user {
        return None;
    }
    Some(StructNestedUser {
        slot_ident: format_ident!("__child_nested_{}_", field.index),
        generic_ident: format_ident!("{}{}", generic_prefix, ordinal),
        factory_generic_ident: format_ident!("{}{}", factory_generic_prefix, ordinal),
        factory_slot: format_ident!("__child_nested_factory_{}_", field.index),
        user_ty,
    })
}

/// 取「容器元素 / 数组元素 / 包装内部是借用切片，且切片元素是用户类型」形态的
/// 用户类型 `Inner`（`Vec<&'a [Inner]>` / `[&'a [Inner]; N]` /
/// `Box<&'a [Inner]>` 中的 `Inner`）；形态不匹配时返回 `None`。
fn container_slice_user_ty_(node: &crate::wire_::Node, ty: &Type) -> Option<Type> {
    let (slice_ty, slice_elem_is_user) = if let Some((_, elem)) = node.seq_parts_() {
        let (_, slice_elem) = elem.slice_parts_()?;
        (crate::schema_::sequence_elem_ty_(ty), slice_elem.is_user_())
    } else if let Some((_, elem)) = node.array_parts_() {
        let (_, slice_elem) = elem.slice_parts_()?;
        (
            crate::schema_::array_elem_decl_ty_(ty),
            slice_elem.is_user_(),
        )
    } else if let Some((_, inner)) = node.wrapper_parts_() {
        let (_, slice_elem) = inner.slice_parts_()?;
        (crate::schema_::wrapper_inner_ty_(ty), slice_elem.is_user_())
    } else {
        return None;
    };
    slice_elem_is_user.then(|| crate::schema_::borrowed_slice_elem_ty_(&slice_ty))
}

/// 收集 struct 的 `Vec<用户类型>` / `Vec<Option<用户类型>>` 字段，以及 S4 新增的
/// 「容器 / 数组 / 包装内部是借用切片，切片元素是用户类型」形态。
fn struct_vec_children_(fields: &[FieldSchema]) -> Vec<StructVecChild> {
    let mut children = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped || field.adapter_.encode_.is_some() {
            continue;
        }
        let user_ty = if field.node.seq_user_parts_().is_some()
            || field.node.array_user_parts_().is_some()
            || field.node.owned_slice_user_parts_().is_some()
            || field.node.slice_user_parts_().is_some()
        {
            crate::schema_::seq_user_elem_ty_(&field.ty)
        } else if let Some(user_ty) = container_slice_user_ty_(&field.node, &field.ty) {
            user_ty
        } else {
            continue;
        };
        let ordinal = children.len();
        children.push(StructVecChild {
            field_index: field.index,
            slot_ident: format_ident!("__child_vec_{}_", ordinal),
            generic_ident: format_ident!("__GV{}", ordinal),
            factory_generic_ident: format_ident!("__GVF{}", ordinal),
            factory_slot: format_ident!("__child_vec_factory_{}_", ordinal),
            user_ty,
        });
    }
    children
}

/// 已切换编码容器子机的 struct 字段接线信息（批次 1–6）。
///
/// S3 起所有支持形态都走可组合容器子机；未接入机器的字段（如字段位置
/// `Option<Box<leaf>>`）仍走扁平内联 arm（见 `build_encode_field_arm_`）。
struct SeqMachineEnc {
    /// 字段下标。
    field_index_: usize,
    /// 字段成员访问 tokens（可选字段 `None` 分支取 `__value.field.as_ref()`）。
    field_member_: TokenStream2,
    /// 字段是否为 `Option<Vec<...>>`。
    field_optional_: bool,
    /// 机器类型（generator 槽类型）。
    machine_ty_: TokenStream2,
    /// 机器定义 tokens（整批拼进同一模块作用域）。
    definitions_: Vec<TokenStream2>,
    /// 非可选字段的机器构造表达式（data = `(&__value.field)`）。
    ctor_: TokenStream2,
    /// 可选字段 `Some(__vec)` 分支的机器构造表达式（data = `__vec`）。
    ctor_optional_: TokenStream2,
    /// `None` 分支写 null 的元素 kind tokens（与旧扁平 arm 一致）。
    kind_tokens_: TokenStream2,
}

/// 各批次形态“父 generator 既有子机槽 / 用户 generator 对”的收集结果集合。
///
/// 与解码侧 `SeqMachineChildren` 对称：批次增加形态时扩字段而不是继续给
/// 收集器加参数（避免 `clippy::too_many_arguments`）。
struct SeqMachineEncChildren<'a> {
    /// 用户类型字段（含单值包装用户类型）的既有 generator 槽。
    children_: &'a [StructChild],
    /// `Vec<User>` / 数组 / owned 切片 / 借用切片的既有 generator 槽。
    vec_children_: &'a [StructVecChild],
    /// 内联嵌套序列的内层用户 generator 槽。
    nested_children_: &'a [StructNestedChild],
    /// map 内联序列的内层用户 generator 槽。
    map_nested_children_: &'a [StructMapNestedChild],
    /// 自由 map 用户类型 value 的既有 generator 槽。
    map_children_: &'a [StructMapChild],
    /// `Vec<map>` 内层用户类型 value 的既有 generator 槽。
    vec_map_children_: &'a [StructVecMapChild],
}

/// 生成容器字段的编码子 generator（批次 1–6）。
fn collect_seq_enc_machines_(
    fields: &[FieldSchema],
    schema: &TypeSchema,
    children: &SeqMachineEncChildren<'_>,
) -> Result<Vec<SeqMachineEnc>> {
    let alloc_ctx = crate::schema_::AllocContext::new_(schema);
    let mut ordinal = 0usize;
    let mut machines: Vec<SeqMachineEnc> = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped || field.adapter_.encode_.is_some() {
            continue;
        }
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
        // S4：序列元素是其它容器（数组 / 单值包装 / owned 切片）。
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
        // 字段位置 `Option<Box<T>>`（内部是 leaf 形态）暂继续走旧扁平路径：
        // `or_null()` 不覆盖 `NeedValue`，null 由父机的 `Value{Null}` 分支处理。
        let is_wrapped = node.wrapper_parts_().is_some()
            && !(field.presence == Presence::Optional
                && (node.wrapper_leaf_parts_().is_some()
                    || node.wrapper_borrowed_parts_().is_some()));
        let is_wrapped_user = is_wrapped && node.wrapper_user_parts_().is_some();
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
        // 元素 kind：借用 leaf 切片与 `VecLeaf` 用元素 kind（旧扁平 `None`
        // 分支写 `WriteValue{kind, Null}`）；owned 切片 leaf 元素的旧扁平
        // `None` 分支也写元素 kind；其余（用户 / 嵌套 / 数组 / 包装）用 Unit
        // （与旧扁平对应 arm 的 None 分支一致）。
        let mut kind = crate::schema_::LeafKind::Unit;
        // 解析复用父 generator 的用户子机泛型对与工厂槽（用户元素 / 内层用户元素）。
        // `wrapper_child_slot`：`WrappedUser` 的父 generator 用户子 generator 槽。
        let mut wrapper_child_slot: Option<Ident> = None;
        let (pair, factory_slot) = if is_user
            || is_borrowed_user
            || (is_array && field.node.array_user_parts_().is_some())
            || (is_owned && field.node.owned_slice_user_parts_().is_some())
        {
            let child = children
                .vec_children_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    Error::new_spanned(
                        &field.ty,
                        "内部错误：容器用户元素字段缺少既有用户 generator 槽信息（接线不一致）",
                    )
                })?;
            (
                Some((
                    child.generic_ident.clone(),
                    child.factory_generic_ident.clone(),
                )),
                Some(child.factory_slot.clone()),
            )
        } else if is_nested {
            let child = children.nested_children_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    Error::new_spanned(
                        &field.ty,
                        "内部错误：嵌套内联序列字段缺少既有用户 generator 槽信息（batch 4 接线不一致）",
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
            let child = children.map_nested_children_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    Error::new_spanned(
                        &field.ty,
                        "内部错误：map 内联序列字段缺少既有用户 generator 槽信息（batch 4 接线不一致）",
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
            // `MapUser` 的 value 用户类型子 generator 复用父 parser 的 `__GM{n}` /
            // `__GMF{n}`（batch 5）；`MapLeaf` 没有用户子 generator。
            if field.node.map_user_parts_().is_some() {
                {
                    let child = children
                        .map_children_
                        .iter()
                        .find(|child| child.field_index == field.index)
                        .ok_or_else(|| {
                            Error::new_spanned(
                                &field.ty,
                                "内部错误：MapUser 字段缺少既有用户 generator 槽信息（batch 5 接线不一致）",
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
        } else if is_vec_map {
            // `Vec<map>` 的内层用户类型 value 子 generator 复用父 parser 的
            // `__CVM{n}` / `__CVMF{n}`（batch 5）。
            let child = children.vec_map_children_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    Error::new_spanned(
                        &field.ty,
                        "内部错误：Vec<map> 字段缺少既有用户 generator 槽信息（batch 5 接线不一致）",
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
        } else if is_wrapped_user {
            // `Box<Inner>` 编码复用父 generator 的 `__G{n}` 用户子 generator；
            // 转发 generator 构造时由父机 `take()` 该槽传入（无工厂泛型）。
            let child = children
                .children_
                .iter()
                .find(|child| child.field_index == field.index)
                .ok_or_else(|| {
                    Error::new_spanned(
                        &field.ty,
                        "内部错误：WrappedUser 字段缺少既有用户 generator 槽信息（batch 6 接线不一致）",
                    )
                })?;
            wrapper_child_slot = Some(child.slot_ident.clone());
            (
                Some((child.generic_ident.clone(), child.generic_ident.clone())),
                None,
            )
        } else {
            (None, None)
        };
        // S4：新放开的容器组合（`Vec<&'a [Inner]>` / `[&'a [Inner]; N]` /
        // `Box<&'a [Inner]>`）里的用户类型元素复用 `vec_children_` 的工厂槽；
        // 其余「含用户类型但接线不支持」的深层组合在宏期给出明确错误。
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
        if is_leaf || is_borrowed_leaf {
            if let Some((_, field_kind, _)) = field.node.seq_leaf_parts_() {
                kind = field_kind;
            } else if let Some((field_kind, _)) = field.node.slice_leaf_parts_() {
                kind = field_kind;
            }
        } else if is_owned
            && field.node.owned_slice_user_parts_().is_none()
            && let Some((_, field_kind)) = field.node.owned_slice_leaf_parts_()
        {
            kind = field_kind;
        }
        let ctx = crate::enc_machine_::EncMachineCtx {
            owner_ident_: &schema.ident,
            tag_width_: schema.tag_width.tokens(),
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: pair.as_ref().map(|(child, factory)| (child, factory)),
        };
        let tokens =
            crate::enc_machine_::emit_enc_machines_(&field.node, &field.ty, &mut ordinal, &ctx)?;
        let field_member = field.member_tokens_();
        // 数据引用表达式：数组借出 `&[E]`、owned 切片 / 单值包装解引用到内部
        // 值；`WrappedUser` 的转发 generator 不需要数据（`()`）。
        let mut data_expr = quote! { (&__value.#field_member) };
        let mut data_expr_optional = quote! { __vec };
        if is_wrapped_user {
            data_expr = quote! { () };
            data_expr_optional = quote! { () };
        } else if is_array {
            data_expr = quote! { (&__value.#field_member[..]) };
            data_expr_optional = quote! { (&__vec[..]) };
        } else if is_owned || is_wrapped {
            // `Box<[T]>` / `Rc<[T]>` / `Arc<[T]>` / `Box<T>` / `Rc<T>` / `Arc<T>`：
            // 一次解引用得到容器内部值，再借出（`&*field` 而非 `&**field`：后者
            // 对 `Rc<[T]>` / `Arc<String>` 会继续解引用到 unsized / `str`）。
            data_expr = quote! { (&*__value.#field_member) };
            data_expr_optional = quote! { (&**__vec) };
        }
        let mut factory_expr = quote! { () };
        if let Some(factory_slot) = factory_slot {
            factory_expr = quote! { self.#factory_slot };
        }
        if let Some(child_slot) = &wrapper_child_slot {
            factory_expr = quote! { self.#child_slot.take() };
        }
        let ctor = tokens.machine_ctor_expr_(&crate::enc_machine_::EncMachineCtorArgs {
            data_: data_expr,
            config_: quote! { self.config_.clone() },
            factory_: factory_expr.clone(),
        });
        let ctor_optional = tokens.machine_ctor_expr_(&crate::enc_machine_::EncMachineCtorArgs {
            data_: data_expr_optional,
            config_: quote! { self.config_.clone() },
            factory_: factory_expr,
        });
        machines.push(SeqMachineEnc {
            field_index_: field.index,
            field_member_: field.member_tokens_(),
            field_optional_: field.presence == Presence::Optional,
            machine_ty_: tokens.machine_ty_tokens_(),
            definitions_: tokens.definitions_().to_vec(),
            ctor_: ctor,
            ctor_optional_: ctor_optional,
            kind_tokens_: kind.token_kind(),
        });
    }
    Ok(machines)
}

/// 生成机器字段在 `next()` 中 `MachineBegin` 状态的动作（构造 generator 并取首个动作）。
fn build_seq_machine_begin_arms_(
    machines: &[SeqMachineEnc],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    machines
        .iter()
        .map(|machine| {
            let field_index = machine.field_index_;
            let machine_slot = format_ident!("__machine_{}_", field_index);
            let field_member = &machine.field_member_;
            let ctor = &machine.ctor_;
            let ctor_optional = &machine.ctor_optional_;
            let kind_tokens = &machine.kind_tokens_;
            if machine.field_optional_ {
                quote! {
                    #field_index => {
                        match __value.#field_member.as_ref() {
                            ::core::option::Option::Some(__vec) => {
                                let mut __machine = #ctor_optional;
                                let __action = __machine.next();
                                self.#machine_slot =
                                    ::core::option::Option::Some(__machine);
                                self.state_ = #state_ident::MachineActive(#field_index);
                                return __action;
                            }
                            ::core::option::Option::None => {
                                self.state_ = #state_ident::FieldEnd(#field_index);
                                return EncodeAction::WriteValue {
                                    kind: #kind_tokens,
                                    value: ::abs_denco::message::EncodeValue::Null,
                                };
                            }
                        }
                    }
                }
            } else {
                quote! {
                    #field_index => {
                        let mut __machine = #ctor;
                        let __action = __machine.next();
                        self.#machine_slot = ::core::option::Option::Some(__machine);
                        self.state_ = #state_ident::MachineActive(#field_index);
                        return __action;
                    }
                }
            }
        })
        .collect()
}

/// 生成机器字段在 `next()` 中 `MachineActive` 状态的动作（推进子 generator）。
fn build_seq_machine_active_arms_(
    machines: &[SeqMachineEnc],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    machines
        .iter()
        .map(|machine| {
            let field_index = machine.field_index_;
            let machine_slot = format_ident!("__machine_{}_", field_index);
            quote! {
                #field_index => {
                    let __action = match self.#machine_slot.as_mut() {
                        ::core::option::Option::Some(__machine) => __machine.next(),
                        ::core::option::Option::None => {
                            self.state_ = #state_ident::Done;
                            return EncodeAction::Done;
                        }
                    };
                    if matches!(__action, EncodeAction::Done) {
                        let _ = self.#machine_slot.take();
                        self.state_ = #state_ident::FieldEnd(#field_index);
                        continue;
                    }
                    return __action;
                }
            }
        })
        .collect()
}

/// 生成机器字段的 ack 转发 arm（子 generator 的动作回报）。
fn build_seq_machine_ack_arms_(machines: &[SeqMachineEnc]) -> Vec<TokenStream2> {
    machines
        .iter()
        .map(|machine| {
            let field_index = machine.field_index_;
            let machine_slot = format_ident!("__machine_{}_", field_index);
            quote! {
                #field_index => {
                    if let ::core::option::Option::Some(__machine) = self.#machine_slot.as_mut() {
                        __machine.ack(__ack);
                    }
                }
            }
        })
        .collect()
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
    let value_ty = schema.self_ty_tokens_();
    let user_encode_params = schema.encode_impl_params_();
    let user_generic_args = schema.generic_args_();
    let use_tokens = if user_generic_args.is_empty() {
        quote! { 'v }
    } else {
        quote! { 'v, #(#user_generic_args),* }
    };
    let delegate_bounds = delegate_encode_bounds_(schema);
    let mut machine_predicates = schema.machine_where_predicates_();
    machine_predicates.extend(delegate_bounds.iter().cloned());
    let machine_where = schema_::where_tokens_(&machine_predicates);
    let mut entry_predicates = schema.user_where_predicates_();
    entry_predicates.extend(delegate_bounds);
    let entry_where = schema_::where_tokens_(&entry_predicates);
    let tr_encode_impl = build_tr_encode_impl_(schema);
    let fields = &struct_schema.fields;
    let field_count = fields.len();
    let children = struct_children_(fields)?;
    let vec_children = struct_vec_children_(fields);
    let nested_children = struct_nested_children_(fields);
    let map_nested_children = struct_map_nested_children_(fields);
    let map_children = struct_map_children_(fields);
    let vec_map_children = struct_vec_map_children_(fields);
    // 批次 1/2/3/4/5：`Vec<leaf>` / `Vec<User>` / 借用切片 / 内联嵌套序列 /
    // map 内联序列 / 自由 map / `Vec<map>` 走编码容器子机。
    let machine_children = SeqMachineEncChildren {
        children_: &children,
        vec_children_: &vec_children,
        nested_children_: &nested_children,
        map_nested_children_: &map_nested_children,
        map_children_: &map_children,
        vec_map_children_: &vec_map_children,
    };
    let seq_machines = collect_seq_enc_machines_(fields, schema, &machine_children)?;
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
    let seq_machine_begin_arms = build_seq_machine_begin_arms_(&seq_machines, &state_ident);
    let seq_machine_active_arms = build_seq_machine_active_arms_(&seq_machines, &state_ident);
    let seq_machine_ack_arms = build_seq_machine_ack_arms_(&seq_machines);

    let generic_params: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let generic = &child.generic_ident;
            quote! { #generic: ::abs_denco::message::TrMessageEncoder<'v> }
        })
        .collect();
    let generic_idents: Vec<&Ident> = children.iter().map(|child| &child.generic_ident).collect();
    let child_slot_decls: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            let generic = &child.generic_ident;
            quote! { #slot: ::core::option::Option<#generic>, }
        })
        .collect();
    let child_params: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            let generic = &child.generic_ident;
            if child.optional {
                quote! { #slot: ::core::option::Option<#generic> }
            } else {
                quote! { #slot: #generic }
            }
        })
        .collect();
    let child_inits: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            if child.optional {
                quote! { #slot, }
            } else {
                quote! { #slot: ::core::option::Option::Some(#slot), }
            }
        })
        .collect();
    let child_ctor_args: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let field_member = &child.field_member_;
            if let Some(adapter) = &child.adapter_ {
                let user_ty = &child.user_ty;
                quote! {
                    <#adapter as ::abs_denco::message::TrEncode<#user_ty>>::encoder_with_ctx(
                        &self.#field_member,
                        *config,
                    )
                }
            } else if child.delegate {
                let user_ty = &child.user_ty;
                quote! {
                    <#user_ty as ::abs_denco::message::TrEncode>::encoder_with_ctx(
                        &self.#field_member,
                        *config,
                    )
                }
            } else if child.optional {
                quote! {
                    self.#field_member
                        .as_ref()
                        .map(|__inner| __inner.denco_encoder(config))
                }
            } else if child.wrapper.is_some() {
                quote! { (&*self.#field_member).denco_encoder(config) }
            } else {
                quote! { self.#field_member.denco_encoder(config) }
            }
        })
        .collect();
    let vec_generic_params: Vec<TokenStream2> = vec_children
        .iter()
        .map(|child| {
            let generic = &child.generic_ident;
            quote! { #generic: ::abs_denco::message::TrMessageEncoder<'v> }
        })
        .collect();
    let vec_factory_generic_params: Vec<TokenStream2> = vec_children
        .iter()
        .map(|child| {
            let factory_generic = &child.factory_generic_ident;
            let generic = &child.generic_ident;
            let user_ty = &child.user_ty;
            quote! {
                #factory_generic: ::core::ops::Fn(
                    &'v #user_ty,
                    &::abs_denco::message::MessageConfig,
                ) -> #generic
                    + ::core::marker::Copy
            }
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
    let vec_child_slot_decls: Vec<TokenStream2> = vec_children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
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
            let slot = &child.slot_ident;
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
            quote! {
                |__elem: &'v #user_ty, __config: &::abs_denco::message::MessageConfig| {
                    __elem.denco_encoder(__config)
                }
            }
        })
        .collect();
    let map_generic_params: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            let generic = &child.generic_ident;
            quote! { #generic: ::abs_denco::message::TrMessageEncoder<'v> }
        })
        .collect();
    let map_factory_generic_params: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            let factory_generic = &child.factory_generic_ident;
            let generic = &child.generic_ident;
            let user_ty = &child.user_ty;
            quote! {
                #factory_generic: ::core::ops::Fn(
                    &'v #user_ty,
                    &::abs_denco::message::MessageConfig,
                ) -> #generic
                    + ::core::marker::Copy
            }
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
    let map_child_slot_decls: Vec<TokenStream2> = map_children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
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
            let slot = &child.slot_ident;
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
            quote! {
                |__elem: &'v #user_ty, __config: &::abs_denco::message::MessageConfig| {
                    __elem.denco_encoder(__config)
                }
            }
        })
        .collect();
    // 嵌套内联序列 / map 内联序列：内层用户类型子 generator 的泛型/槽/工厂。
    let nested_user_generic_params: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let generic = &user.generic_ident;
            quote! { #generic: ::abs_denco::message::TrMessageEncoder<'v> }
        })
        .collect();
    let nested_user_factory_generic_params: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let factory_generic = &user.factory_generic_ident;
            let generic = &user.generic_ident;
            let user_ty = &user.user_ty;
            quote! {
                #factory_generic: ::core::ops::Fn(
                    &'v #user_ty,
                    &::abs_denco::message::MessageConfig,
                ) -> #generic
                    + ::core::marker::Copy
            }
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
    let nested_user_slot_decls: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.slot_ident;
            let generic = &user.generic_ident;
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
            }
        })
        .collect();
    let nested_user_params: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let nested_user_inits: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.slot_ident;
            let factory_slot = &user.factory_slot;
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
            }
        })
        .collect();
    let nested_user_ctor_args: Vec<TokenStream2> = nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let user_ty = &user.user_ty;
            quote! {
                |__elem: &'v #user_ty, __config: &::abs_denco::message::MessageConfig| {
                    __elem.denco_encoder(__config)
                }
            }
        })
        .collect();
    let map_nested_user_generic_params: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let generic = &user.generic_ident;
            quote! { #generic: ::abs_denco::message::TrMessageEncoder<'v> }
        })
        .collect();
    let map_nested_user_factory_generic_params: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let factory_generic = &user.factory_generic_ident;
            let generic = &user.generic_ident;
            let user_ty = &user.user_ty;
            quote! {
                #factory_generic: ::core::ops::Fn(
                    &'v #user_ty,
                    &::abs_denco::message::MessageConfig,
                ) -> #generic
                    + ::core::marker::Copy
            }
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
    let map_nested_user_slot_decls: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.slot_ident;
            let generic = &user.generic_ident;
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! {
                #slot: ::core::option::Option<#generic>,
                #factory_slot: #factory_generic,
            }
        })
        .collect();
    let map_nested_user_params: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let factory_slot = &user.factory_slot;
            let factory_generic = &user.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let map_nested_user_inits: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.slot_ident;
            let factory_slot = &user.factory_slot;
            quote! {
                #slot: ::core::option::Option::None,
                #factory_slot,
            }
        })
        .collect();
    let map_nested_user_ctor_args: Vec<TokenStream2> = map_nested_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let user_ty = &user.user_ty;
            quote! {
                |__elem: &'v #user_ty, __config: &::abs_denco::message::MessageConfig| {
                    __elem.denco_encoder(__config)
                }
            }
        })
        .collect();
    // `Vec<map>` / `Vec<Option<map>>` 字段：用户类型 value 子 generator。
    let vec_map_generic_params: Vec<TokenStream2> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let generic = &user.generic_ident;
            quote! { #generic: ::abs_denco::message::TrMessageEncoder<'v> }
        })
        .collect();
    let vec_map_factory_generic_params: Vec<TokenStream2> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let factory_generic = &user.factory_generic_ident;
            let generic = &user.generic_ident;
            let user_ty = &user.user_ty;
            quote! {
                #factory_generic: ::core::ops::Fn(
                    &'v #user_ty,
                    &::abs_denco::message::MessageConfig,
                ) -> #generic
                    + ::core::marker::Copy
            }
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
    let vec_map_child_slot_decls: Vec<TokenStream2> = vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref())
        .map(|user| {
            let slot = &user.slot_ident;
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
            let slot = &user.slot_ident;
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
            quote! {
                |__elem: &'v #user_ty, __config: &::abs_denco::message::MessageConfig| {
                    __elem.denco_encoder(__config)
                }
            }
        })
        .collect();
    let lifetime_generic_params: Vec<TokenStream2> = Vec::new();
    let all_generic_params: Vec<TokenStream2> = lifetime_generic_params
        .iter()
        .chain(generic_params.iter())
        .chain(vec_generic_params.iter())
        .chain(vec_factory_generic_params.iter())
        .chain(map_generic_params.iter())
        .chain(map_factory_generic_params.iter())
        .chain(nested_user_generic_params.iter())
        .chain(nested_user_factory_generic_params.iter())
        .chain(map_nested_user_generic_params.iter())
        .chain(map_nested_user_factory_generic_params.iter())
        .chain(vec_map_generic_params.iter())
        .chain(vec_map_factory_generic_params.iter())
        .cloned()
        .collect();
    let all_generic_idents: Vec<TokenStream2> = generic_idents
        .iter()
        .map(|ident| quote! { #ident })
        .chain(vec_generic_idents.iter().map(|ident| quote! { #ident }))
        .chain(
            vec_factory_generic_idents
                .iter()
                .map(|ident| quote! { #ident }),
        )
        .chain(map_generic_idents.iter().map(|ident| quote! { #ident }))
        .chain(
            map_factory_generic_idents
                .iter()
                .map(|ident| quote! { #ident }),
        )
        .chain(
            nested_user_generic_idents
                .iter()
                .map(|ident| quote! { #ident }),
        )
        .chain(
            nested_user_factory_generic_idents
                .iter()
                .map(|ident| quote! { #ident }),
        )
        .chain(
            map_nested_user_generic_idents
                .iter()
                .map(|ident| quote! { #ident }),
        )
        .chain(
            map_nested_user_factory_generic_idents
                .iter()
                .map(|ident| quote! { #ident }),
        )
        .chain(vec_map_generic_idents.iter().map(|ident| quote! { #ident }))
        .chain(
            vec_map_factory_generic_idents
                .iter()
                .map(|ident| quote! { #ident }),
        )
        .collect();
    let all_child_slot_decls: Vec<TokenStream2> = child_slot_decls
        .iter()
        .chain(vec_child_slot_decls.iter())
        .chain(map_child_slot_decls.iter())
        .chain(nested_user_slot_decls.iter())
        .chain(map_nested_user_slot_decls.iter())
        .chain(vec_map_child_slot_decls.iter())
        .cloned()
        .collect();
    let all_child_params: Vec<TokenStream2> = child_params
        .iter()
        .chain(vec_child_params.iter())
        .chain(map_child_params.iter())
        .chain(nested_user_params.iter())
        .chain(map_nested_user_params.iter())
        .chain(vec_map_child_params.iter())
        .cloned()
        .collect();
    let all_child_inits: Vec<TokenStream2> = child_inits
        .iter()
        .chain(vec_child_inits.iter())
        .chain(map_child_inits.iter())
        .chain(nested_user_inits.iter())
        .chain(map_nested_user_inits.iter())
        .chain(vec_map_child_inits.iter())
        .cloned()
        .collect();
    let all_child_ctor_args: Vec<TokenStream2> = child_ctor_args
        .iter()
        .chain(vec_child_ctor_args.iter())
        .chain(map_child_ctor_args.iter())
        .chain(nested_user_ctor_args.iter())
        .chain(map_nested_user_ctor_args.iter())
        .chain(vec_map_child_ctor_args.iter())
        .cloned()
        .collect();
    let count_exprs: Vec<TokenStream2> = fields
        .iter()
        .map(|field| {
            let present = present_expr_(field, quote! { config });
            quote! { if #present { __count += 1usize; } }
        })
        .collect();
    let scan_checks: Vec<TokenStream2> = fields
        .iter()
        .map(|field| {
            let present = present_expr_(field, quote! { self.config_ });
            let index = field.index;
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
        .map(|field| build_encode_field_arm_(field, state_ident.clone(), &seq_machines))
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

    let child_begin_ack_arms: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            quote! {
                #field_index => {
                    if matches!(__ack, ::abs_denco::message::EncodeAck::FieldBegin) {
                        self.state_ = #state_ident::ChildActive(#field_index);
                    }
                }
            }
        })
        .collect();
    let child_active_arms: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let slot = &child.slot_ident;
            quote! {
                #field_index => {
                    let __action = match self.#slot.as_mut() {
                        ::core::option::Option::Some(__child) => __child.next(),
                        ::core::option::Option::None => {
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    };
                    if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                        self.state_ = #state_ident::Fields(#field_index + 1usize);
                        continue;
                    }
                    return __action;
                }
            }
        })
        .collect();
    let child_active_ack_arms: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let slot = &child.slot_ident;
            quote! {
                #field_index => {
                    if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                        __child.ack(__ack);
                    }
                }
            }
        })
        .collect();

    let encode_generic_params: Vec<TokenStream2> = user_encode_params
        .iter()
        .cloned()
        .chain(all_generic_params.iter().cloned())
        .collect();
    let encode_generic_args: Vec<TokenStream2> = user_generic_args
        .iter()
        .cloned()
        .chain(all_generic_idents.iter().map(|ident| quote! { #ident }))
        .collect();

    // tuple struct：外层包裹内层具名 struct generator，把 struct 动作翻译成
    // 字段序列动作（WriteStructBegin→WriteSeqBegin、WriteField*→WriteValue、
    // WriteStructEnd→WriteSeqEnd；丢弃字段 key 与 FieldBegin/FieldEnd，ack 反向映射）。
    let (tuple_wrapper_tokens, entry_body) = if struct_schema.tuple_ {
        let wrapper_ident = format_ident!("__DencoTupleEncode{}", ident);
        let tuple_state_ident = format_ident!("__DencoTupleEncode{}State", ident);
        let mut wrapper_params: Vec<TokenStream2> = vec![quote! { 'v }];
        wrapper_params.extend(user_encode_params.iter().cloned());
        wrapper_params.push(quote! { __G });
        let mut wrapper_where_preds = schema.machine_where_predicates_();
        wrapper_where_preds.extend(delegate_encode_bounds_(schema));
        wrapper_where_preds.push(quote! {
            __G: ::abs_denco::message::TrMessageEncoder<'v, Value = #value_ty>
        });
        let wrapper_where = schema_::where_tokens_(&wrapper_where_preds);
        let wrapper_args: Vec<TokenStream2> = core::iter::once(quote! { 'v })
            .chain(user_generic_args.iter().cloned())
            .chain(core::iter::once(quote! { __G }))
            .collect();
        let tokens = quote! {
            #[allow(non_camel_case_types)]
            #[derive(Clone, Copy, Debug, PartialEq, Eq)]
            enum #tuple_state_ident {
                StructBegin,
                StructEnd,
                Field,
                Other,
                None,
            }

            #[allow(non_camel_case_types)]
            struct #wrapper_ident<#(#wrapper_params),*> #wrapper_where {
                inner_: __G,
                pending_: #tuple_state_ident,
                depth_: usize,
                marker_: ::core::marker::PhantomData<(&'v (), fn() -> #value_ty)>,
            }

            impl<#(#wrapper_params),*> #wrapper_ident<#(#wrapper_args),*> #wrapper_where {
                fn new_(inner_: __G) -> Self {
                    Self {
                        inner_,
                        pending_: #tuple_state_ident::None,
                        depth_: 0usize,
                        marker_: ::core::marker::PhantomData,
                    }
                }
            }

            #[automatically_derived]
            impl<#(#wrapper_params),*> ::abs_denco::message::TrMessageEncoder<'v>
                for #wrapper_ident<#(#wrapper_args),*> #wrapper_where
            {
                type Value = #value_ty;

                const TAG_WIDTH: ::abs_denco::message::TagWidth =
                    <__G as ::abs_denco::message::TrMessageEncoder<'v>>::TAG_WIDTH;

                fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                    use ::abs_denco::message::{EncodeAck, EncodeAction};
                    loop {
                        match self.inner_.next() {
                            EncodeAction::Done => {
                                self.pending_ = #tuple_state_ident::None;
                                return EncodeAction::Done;
                            }
                            EncodeAction::WriteStructBegin { count, key_width } => {
                                // 只有最外层 struct 自己的开始动作翻译成序列开始；
                                // 字段值里的嵌套用户类型 / enum struct 载荷会再次
                                // 发出 `WriteStructBegin`，必须原样透传（含 ack）。
                                if self.depth_ == 0usize {
                                    self.depth_ = 1usize;
                                    self.pending_ = #tuple_state_ident::StructBegin;
                                    return EncodeAction::WriteSeqBegin { count };
                                }
                                self.depth_ += 1usize;
                                self.pending_ = #tuple_state_ident::Other;
                                return EncodeAction::WriteStructBegin { count, key_width };
                            }
                            EncodeAction::WriteStructEnd => {
                                if self.depth_ == 1usize {
                                    self.depth_ = 0usize;
                                    self.pending_ = #tuple_state_ident::StructEnd;
                                    return EncodeAction::WriteSeqEnd;
                                }
                                if self.depth_ > 1usize {
                                    self.depth_ -= 1usize;
                                }
                                self.pending_ = #tuple_state_ident::Other;
                                return EncodeAction::WriteStructEnd;
                            }
                            EncodeAction::WriteField { field, key_width, kind, value } => {
                                if self.depth_ == 1usize {
                                    self.pending_ = #tuple_state_ident::Field;
                                    return EncodeAction::WriteValue { kind, value };
                                }
                                self.pending_ = #tuple_state_ident::Other;
                                return EncodeAction::WriteField { field, key_width, kind, value };
                            }
                            EncodeAction::WriteFieldBegin { field, key_width } => {
                                if self.depth_ == 1usize {
                                    self.inner_.ack(EncodeAck::FieldBegin);
                                    continue;
                                }
                                self.pending_ = #tuple_state_ident::Other;
                                return EncodeAction::WriteFieldBegin {
                                    field,
                                    key_width,
                                };
                            }
                            EncodeAction::WriteFieldEnd => {
                                if self.depth_ == 1usize {
                                    self.inner_.ack(EncodeAck::FieldEnd);
                                    continue;
                                }
                                self.pending_ = #tuple_state_ident::Other;
                                return EncodeAction::WriteFieldEnd;
                            }
                            __other => {
                                self.pending_ = #tuple_state_ident::Other;
                                return __other;
                            }
                        }
                    }
                }

                fn ack(&mut self, __ack: ::abs_denco::message::EncodeAck) {
                    use ::abs_denco::message::EncodeAck;
                    match self.pending_ {
                        #tuple_state_ident::StructBegin => {
                            self.inner_.ack(EncodeAck::StructBegin);
                        }
                        #tuple_state_ident::StructEnd => {
                            self.inner_.ack(EncodeAck::StructEnd);
                        }
                        #tuple_state_ident::Field => {
                            self.inner_.ack(EncodeAck::Field);
                        }
                        #tuple_state_ident::Other | #tuple_state_ident::None => {
                            self.inner_.ack(__ack);
                        }
                    }
                    self.pending_ = #tuple_state_ident::None;
                }
            }
        };
        let wrapped = quote! {
            #wrapper_ident::<'v, #(#user_generic_args,)* _>::new_(
                #encoder_ident::new_(self, *config, #(#all_child_ctor_args),*),
            )
        };
        (tokens, wrapped)
    } else {
        (
            quote! {},
            quote! { #encoder_ident::new_(self, *config, #(#all_child_ctor_args),*) },
        )
    };

    Ok(quote! {
        #(#seq_machine_definitions)*

        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum #state_ident {
            Start,
            Fields(usize),
            FieldBegin(usize),
            SeqElem(usize, usize),
            MachineBegin(usize),
            MachineActive(usize),
            FieldEnd(usize),
            ChildBegin(usize),
            ChildActive(usize),
            Done,
        }

        #[allow(non_camel_case_types)]
        struct #encoder_ident<'v, #(#encode_generic_params),*> #machine_where {
            value_: &'v #value_ty,
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            count_: usize,
            #(#all_child_slot_decls)*
            #(#seq_machine_slot_decls)*
        }

        impl<'v, #(#encode_generic_params),*> #encoder_ident<'v, #(#encode_generic_args),*>
        #machine_where
        {
            #[allow(clippy::too_many_arguments)]
            fn new_(
                __value: &'v #value_ty,
                config: ::abs_denco::message::MessageConfig,
                #(#all_child_params),*
            ) -> Self {
                let mut __count = 0usize;
                #(#count_exprs)*
                #encoder_ident {
                    value_: __value,
                    config_: config,
                    state_: #state_ident::Start,
                    count_: __count,
                    #(#all_child_inits)*
                    #(#seq_machine_slot_inits)*
                }
            }
        }

        #[automatically_derived]
        impl<'v, #(#encode_generic_params),*> ::abs_denco::message::TrMessageEncoder<'v>
            for #encoder_ident<'v, #(#encode_generic_args),*>
        #machine_where
        {
            type Value = #value_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                use ::abs_denco::message::{EncodeAction, TrMessageEncoder};
                let __value = self.value_;
                let __tag_width =
                    <Self as ::abs_denco::message::TrMessageEncoder<'v>>::TAG_WIDTH;
                loop {
                    match self.state_ {
                        #state_ident::Start => {
                            self.state_ = #state_ident::Fields(0usize);
                            return EncodeAction::WriteStructBegin {
                                count: self.count_,
                                key_width: __tag_width,
                            };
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
                            return match __index {
                                #(#dispatch_arms)*
                                _ => {
                                    self.state_ = #state_ident::Done;
                                    EncodeAction::WriteStructEnd
                                }
                            };
                        }
                        #state_ident::FieldBegin(__index) => {
                            return match __index {
                                #(#seq_begin_arms)*
                                _ => EncodeAction::WriteStructEnd,
                            };
                        }
                        #state_ident::SeqElem(__index, __offset) => {
                            return match __index {
                                #(#seq_elem_arms)*
                                _ => EncodeAction::WriteStructEnd,
                            };
                        }
                        #state_ident::FieldEnd(__index) => {
                            return match __index {
                                #(#field_end_arms)*
                                _ => EncodeAction::WriteStructEnd,
                            };
                        }
                        #state_ident::MachineBegin(__index) => match __index {
                            #(#seq_machine_begin_arms)*
                            _ => {
                                self.state_ = #state_ident::Done;
                                return EncodeAction::Done;
                            }
                        },
                        #state_ident::MachineActive(__index) => match __index {
                            #(#seq_machine_active_arms)*
                            _ => {
                                self.state_ = #state_ident::Done;
                                return EncodeAction::Done;
                            }
                        },
                        #state_ident::ChildBegin(__index) => {
                            self.state_ = #state_ident::ChildActive(__index);
                            continue;
                        }
                        #state_ident::ChildActive(__index) => match __index {
                            #(#child_active_arms)*
                            _ => {
                                self.state_ = #state_ident::Done;
                                return EncodeAction::Done;
                            }
                        },
                        #state_ident::Done => return EncodeAction::Done,
                    }
                }
            }

            fn ack(&mut self, __ack: ::abs_denco::message::EncodeAck) {
                use ::abs_denco::message::TrMessageEncoder;
                match self.state_ {
                    #state_ident::MachineActive(__index) => match __index {
                        #(#seq_machine_ack_arms)*
                        _ => {}
                    },
                    #state_ident::ChildBegin(__index) => match __index {
                        #(#child_begin_ack_arms)*
                        _ => {}
                    },
                    #state_ident::ChildActive(__index) => match __index {
                        #(#child_active_ack_arms)*
                        _ => {}
                    },
                    _ => {}
                }
            }
        }

        #tuple_wrapper_tokens

        impl<#(#user_encode_params),*> #value_ty
        #entry_where
        {
            /// 构造借用 `self` 的格式无关编码 generator。
            ///
            /// `config` 为复合层消息策略（`Option` 表示决定 `None` 字段是否
            /// 省略；编码侧由 generator 执行；tuple struct 始终按位置写显式
            /// null）。
            #[automatically_derived]
            pub fn #encoder_name<'v>(
                &'v self,
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageEncoder<'v, Value = Self> + use<#use_tokens> {
                #entry_body
            }
        }

        #tr_encode_impl
    })
}

/// 生成用户类型上的 `TrEncode` impl。
///
/// 编码入口只接收 `TrEncodeCtx`（消息配置），不需要 allocator；生成物调用
/// 同类型的 inherent `denco_encoder`（或改名后的入口），不触碰 generator
/// 状态机。`Self: 'v` 给 generator 的 `&'v Self` 提供 outlives，借用类型的
/// `'a: 'v` / `A: 'v` 由它自动展开。
fn build_tr_encode_impl_(schema: &TypeSchema) -> TokenStream2 {
    let self_ty = schema.self_ty_tokens_();
    let impl_params = schema.encode_impl_params_();
    let generics = if impl_params.is_empty() {
        quote! {}
    } else {
        quote! { <#(#impl_params),*> }
    };
    // 类型级 `encode_as` / `as`：`TrEncode` 直接转发给适配器，不展开自身 schema。
    if let Some(adapter) = &schema.encode_adapter_ {
        let where_clause = schema_::where_tokens_(&schema.user_where_predicates_());
        return quote! {
            #[automatically_derived]
            impl #generics ::abs_denco::message::TrEncode for #self_ty
            #where_clause
            {
                fn encoder_with_ctx<'__v, __C>(
                    value: &'__v Self,
                    ctx: __C,
                ) -> impl ::abs_denco::message::TrMessageEncoder<'__v, Value = Self>
                where
                    __C: ::abs_denco::message::TrEncodeCtx,
                    Self: '__v,
                {
                    <#adapter as ::abs_denco::message::TrEncode<#self_ty>>::encoder_with_ctx(
                        value,
                        ctx,
                    )
                }
            }
        };
    }
    let encoder_name = &schema.encoder_name;
    let mut entry_predicates = schema.user_where_predicates_();
    entry_predicates.extend(delegate_encode_bounds_(schema));
    let entry_where = schema_::where_tokens_(&entry_predicates);
    quote! {
        #[automatically_derived]
        impl #generics ::abs_denco::message::TrEncode for #self_ty
        #entry_where
        {
            fn encoder_with_ctx<'__v, __C>(
                value: &'__v Self,
                ctx: __C,
            ) -> impl ::abs_denco::message::TrMessageEncoder<'__v, Value = Self>
            where
                __C: ::abs_denco::message::TrEncodeCtx,
                Self: '__v,
            {
                let __config =
                    ::abs_denco::message::TrEncodeCtx::message_config(&ctx);
                value.#encoder_name(&__config)
            }
        }
    }
}

/// 生成 `Fields` 状态命中字段后的动作（leaf 直接 `WriteField`，序列先
/// `WriteFieldBegin`）。
fn build_encode_field_arm_(
    field: &FieldSchema,
    state_ident: Ident,
    seq_machines: &[SeqMachineEnc],
) -> TokenStream2 {
    let index = field.index;
    let field_member = field.member_tokens_();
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
    // 编码适配器字段：不透明子 generator，先 `WriteFieldBegin` 再交给子机。
    // 字段缺失 / 省略由外层 `present_expr_`（`Option` 声明类型 + `OptionRepr`）
    // 与 `#[denco(default)]` 决定；到场时整个 `&FieldTy`（含 `&Option<T>`）
    // 交给适配器编码。
    if field.adapter_.encode_.is_some() {
        return quote! {
            #index => {
                self.state_ = #state_ident::ChildBegin(#index);
                EncodeAction::WriteFieldBegin {
                    field: #field_ref,
                    key_width: __tag_width,
                }
            }
        };
    }
    // encode 分发统一入口：只要该字段已收集编码容器子机（批次 1–6 的全部
    // 容器形态），就先 `WriteFieldBegin` 再交给 `MachineBegin` 构造子
    // generator，**不走**旧扁平状态。未接入机器的字段（如字段位置
    // `Option<Box<leaf>>`）继续走下方旧扁平 arm（S3 CP2 收尾）。
    if seq_machines
        .iter()
        .any(|machine| machine.field_index_ == index)
    {
        return quote! {
            #index => {
                self.state_ = #state_ident::MachineBegin(#index);
                EncodeAction::WriteFieldBegin {
                    field: #field_ref,
                    key_width: __tag_width,
                }
            }
        };
    }
    let node = &field.node;
    if let Some(kind) = node.leaf_kind_() {
        let value_expr = leaf_field_value_expr_(field, kind);
        return quote! {
            #index => {
                self.state_ = #state_ident::Fields(#index + 1usize);
                EncodeAction::WriteField {
                    field: #field_ref,
                    key_width: __tag_width,
                    kind: #kind_tokens,
                    value: #value_expr,
                }
            }
        };
    }
    if let Some((_, kind)) = node.wrapper_leaf_parts_() {
        // `Box<u64>` 等包装内部 leaf：wire 上就是内部值，访问时解一层包装。
        let kind_tokens = kind.token_kind();
        let value_expr = if kind == LeafKind::Unit {
            quote! { ::abs_denco::message::EncodeValue::Null }
        } else if field.presence == Presence::Optional {
            let payload_expr = leaf_payload_from_ref_(kind, quote! { (&**__inner) });
            quote! {
                match __value.#field_member.as_ref() {
                    ::core::option::Option::Some(__inner) => #payload_expr,
                    ::core::option::Option::None => {
                        ::abs_denco::message::EncodeValue::Null
                    }
                }
            }
        } else {
            leaf_payload_from_ref_(kind, quote! { (&*__value.#field_member) })
        };
        return quote! {
            #index => {
                self.state_ = #state_ident::Fields(#index + 1usize);
                EncodeAction::WriteField {
                    field: #field_ref,
                    key_width: __tag_width,
                    kind: #kind_tokens,
                    value: #value_expr,
                }
            }
        };
    }
    if node.owned_bytes_() {
        let payload = if field.presence == Presence::Optional {
            quote! {
                match __value.#field_member.as_ref() {
                    ::core::option::Option::Some(__inner) => {
                        ::abs_denco::message::EncodeValue::Bytes(&**__inner)
                    }
                    ::core::option::Option::None => ::abs_denco::message::EncodeValue::Null,
                }
            }
        } else {
            quote! { ::abs_denco::message::EncodeValue::Bytes(&*__value.#field_member) }
        };
        return quote! {
            #index => {
                self.state_ = #state_ident::Fields(#index + 1usize);
                EncodeAction::WriteField {
                    field: #field_ref,
                    key_width: __tag_width,
                    kind: ::abs_denco::message::TokenKind::Bytes,
                    value: #payload,
                }
            }
        };
    }
    if let Some(borrowed) = node.borrowed_leaf_() {
        let kind = borrowed.leaf_kind_();
        let value_expr = leaf_field_value_expr_(field, kind);
        return quote! {
            #index => {
                self.state_ = #state_ident::Fields(#index + 1usize);
                EncodeAction::WriteField {
                    field: #field_ref,
                    key_width: __tag_width,
                    kind: #kind_tokens,
                    value: #value_expr,
                }
            }
        };
    }
    if let Some((_, elem)) = node.wrapper_borrowed_parts_() {
        let kind = elem.leaf_kind_();
        let kind_tokens = kind.token_kind();
        let value_expr = if field.presence == Presence::Optional {
            let payload_expr = leaf_payload_from_ref_(kind, quote! { (&**__inner) });
            quote! {
                match __value.#field_member.as_ref() {
                    ::core::option::Option::Some(__inner) => #payload_expr,
                    ::core::option::Option::None => ::abs_denco::message::EncodeValue::Null,
                }
            }
        } else {
            leaf_payload_from_ref_(kind, quote! { (&*__value.#field_member) })
        };
        return quote! {
            #index => {
                self.state_ = #state_ident::Fields(#index + 1usize);
                EncodeAction::WriteField {
                    field: #field_ref,
                    key_width: __tag_width,
                    kind: #kind_tokens,
                    value: #value_expr,
                }
            }
        };
    }
    if node.seq_borrowed_parts_().is_some() {
        return quote! {
            #index => {
                self.state_ = #state_ident::FieldBegin(#index);
                EncodeAction::WriteFieldBegin {
                    field: #field_ref,
                    key_width: __tag_width,
                }
            }
        };
    }
    if matches!(node.owned_slice_leaf_parts_(), Some((_, LeafKind::Bytes))) {
        let payload = if field.presence == Presence::Optional {
            quote! {
                match __value.#field_member.as_ref() {
                    ::core::option::Option::Some(__inner) => {
                        ::abs_denco::message::EncodeValue::Bytes(&**__inner)
                    }
                    ::core::option::Option::None => ::abs_denco::message::EncodeValue::Null,
                }
            }
        } else {
            quote! { ::abs_denco::message::EncodeValue::Bytes(&*__value.#field_member) }
        };
        return quote! {
            #index => {
                self.state_ = #state_ident::Fields(#index + 1usize);
                EncodeAction::WriteField {
                    field: #field_ref,
                    key_width: __tag_width,
                    kind: ::abs_denco::message::TokenKind::Bytes,
                    value: #payload,
                }
            }
        };
    }
    if node.is_user_() || node.is_delegate_() || node.wrapper_user_parts_().is_some() {
        return if field.presence == Presence::Optional {
            quote! {
                #index => {
                    match __value.#field_member.as_ref() {
                        ::core::option::Option::Some(_) => {
                            self.state_ = #state_ident::ChildBegin(#index);
                            EncodeAction::WriteFieldBegin {
                                field: #field_ref,
                                key_width: __tag_width,
                            }
                        }
                        ::core::option::Option::None => {
                            self.state_ = #state_ident::Fields(#index + 1usize);
                            EncodeAction::WriteField {
                                field: #field_ref,
                                key_width: __tag_width,
                                kind: ::abs_denco::message::TokenKind::Unit,
                                value: ::abs_denco::message::EncodeValue::Null,
                            }
                        }
                    }
                }
            }
        } else {
            quote! {
                #index => {
                    self.state_ = #state_ident::ChildBegin(#index);
                    EncodeAction::WriteFieldBegin {
                        field: #field_ref,
                        key_width: __tag_width,
                    }
                }
            }
        };
    }
    // 其余容器形态（批次 1–6）已由容器子机接管，不会走到这里。
    let _ = field_member;
    quote! {
        #index => {
            self.state_ = #state_ident::Done;
            EncodeAction::WriteStructEnd
        }
    }
}

/// 字段 wire 形态对应的协议 kind。
fn field_kind_tokens_(field: &FieldSchema) -> TokenStream2 {
    let node = &field.node;
    if let Some(kind) = node
        .leaf_kind_()
        .or_else(|| node.wrapper_leaf_parts_().map(|(_, kind)| kind))
    {
        return kind.token_kind();
    }
    if let Some((_, kind, _)) = node.seq_leaf_parts_() {
        return kind.token_kind();
    }
    if let Some((kind, _)) = node.slice_leaf_parts_() {
        return kind.token_kind();
    }
    if let Some(borrowed) = node.borrowed_leaf_() {
        return borrowed.leaf_kind_().token_kind();
    }
    if let Some((_, kind)) = node.owned_slice_leaf_parts_() {
        return kind.token_kind();
    }
    if let Some((kind, _)) = node.array_leaf_parts_() {
        return kind.token_kind();
    }
    if let Some((borrowed, _)) = node.array_borrowed_parts_() {
        return borrowed.leaf_kind_().token_kind();
    }
    if let Some((_, borrowed)) = node.wrapper_borrowed_parts_() {
        return borrowed.leaf_kind_().token_kind();
    }
    quote!(::abs_denco::message::TokenKind::Unit)
}

/// 生成叶子字段的 `EncodeValue` 表达式。
fn leaf_field_value_expr_(field: &FieldSchema, kind: LeafKind) -> TokenStream2 {
    let field_member = field.member_tokens_();
    if kind == LeafKind::Unit {
        return quote! { ::abs_denco::message::EncodeValue::Null };
    }
    if field.presence == Presence::Optional {
        let payload_expr = leaf_payload_from_ref_(kind, quote! { __inner });
        return quote! {
            match __value.#field_member.as_ref() {
                ::core::option::Option::Some(__inner) => #payload_expr,
                ::core::option::Option::None => ::abs_denco::message::EncodeValue::Null,
            }
        };
    }
    leaf_payload_from_ref_(kind, quote! { (&__value.#field_member) })
}

/// 从 `&T` 生成 `EncodeValue` 载荷表达式。
pub(crate) fn leaf_payload_from_ref_(kind: LeafKind, reference: TokenStream2) -> TokenStream2 {
    match kind {
        LeafKind::Unit => quote! { ::abs_denco::message::EncodeValue::Null },
        LeafKind::String => quote! {
            ::abs_denco::message::EncodeValue::String(
                ::core::convert::AsRef::<str>::as_ref(#reference),
            )
        },
        LeafKind::Bytes => quote! {
            ::abs_denco::message::EncodeValue::Bytes(
                ::core::convert::AsRef::<[u8]>::as_ref(#reference),
            )
        },
        other => {
            let variant = other.encode_value_variant_();
            quote! { #variant(*#reference) }
        }
    }
}

/// 生成 `FieldBegin` 状态的动作：序列写 `WriteSeqBegin`，Optional 容器 None
/// 在 `OptionRepr::Null` 下写 `WriteValue{Null}`。
fn build_encode_seq_begin_arm_(field: &FieldSchema, state_ident: Ident) -> Option<TokenStream2> {
    // 未接入容器子机的序列形态只剩「元素是借用 leaf」的旧路径。
    let (container, elem, elem_optional) = field.node.seq_borrowed_parts_()?;
    let kind = elem.leaf_kind_();
    let deref = false;

    let _ = container;
    let index = field.index;
    let field_member = field.member_tokens_();
    let kind_tokens = kind.token_kind();
    let _ = elem_optional;
    let vec_ref = if deref {
        quote! { (&*__value.#field_member) }
    } else {
        quote! { (&__value.#field_member) }
    };
    let body = if field.presence == Presence::Optional {
        quote! {
            match __value.#field_member.as_ref() {
                ::core::option::Option::Some(__vec) => {
                    let __len = __vec.len();
                    self.state_ = #state_ident::SeqElem(#index, 0usize);
                    EncodeAction::WriteSeqBegin { count: __len }
                }
                ::core::option::Option::None => {
                    self.state_ = #state_ident::FieldEnd(#index);
                    EncodeAction::WriteValue {
                        kind: #kind_tokens,
                        value: ::abs_denco::message::EncodeValue::Null,
                    }
                }
            }
        }
    } else {
        quote! {
            let __vec = #vec_ref;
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
    // 未接入容器子机的序列形态只剩「元素是借用 leaf」的旧路径。
    let (container, elem, elem_optional) = field.node.seq_borrowed_parts_()?;
    let kind = elem.leaf_kind_();
    let deref = false;
    let index = field.index;
    let field_member = field.member_tokens_();
    let kind_tokens = kind.token_kind();
    let vec_access = if field.presence == Presence::Optional {
        quote! {
            match __value.#field_member.as_ref() {
                ::core::option::Option::Some(__vec) => __vec,
                ::core::option::Option::None => {
                    return EncodeAction::WriteSeqEnd;
                }
            }
        }
    } else if deref {
        quote! { (&*__value.#field_member) }
    } else {
        quote! { (&__value.#field_member) }
    };
    let element = if kind == LeafKind::Unit {
        quote! { ::abs_denco::message::EncodeValue::Null }
    } else if elem_optional {
        let payload_expr = leaf_payload_from_ref_(kind, quote! { __inner });
        quote! {
            match __elem {
                ::core::option::Option::Some(__inner) => #payload_expr,
                ::core::option::Option::None => ::abs_denco::message::EncodeValue::Null,
            }
        }
    } else {
        leaf_payload_from_ref_(kind, quote! { __elem })
    };
    let elem_ref = container.elem_ref_expr_(quote! { __vec }, quote! { __offset });
    Some(quote! {
        #index => {
            let __vec = #vec_access;
            if __offset < __vec.len() {
                let __elem = #elem_ref;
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
    // leaf / 借用 leaf / owned Bytes 叶子 / 裸用户类型直接写 `WriteField`，
    // 不进入 `FieldEnd`；其余（含机器字段与未接入机器的包装字段）需要收尾 arm。
    if field.node.leaf_kind_().is_some()
        || field.node.borrowed_leaf_().is_some()
        || field.node.owned_bytes_()
        || field.node.is_user_()
    {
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

/// enum 的嵌套子 generator 槽信息。
struct EnumChild {
    context: EnumChildContext,
    slot_ident: Ident,
    generic_ident: Ident,
    /// struct variant 字段是否为 `Option<用户类型>`。
    optional: bool,
    /// 是否为泛型委托（`Wire::Delegate`）；`user_ty` 是类型参数 `B`。
    delegate: bool,
    /// 编码适配器类型（`as` / `encode_as`）；`Some` 表示不透明适配器子 generator。
    adapter_: Option<Type>,
    /// payload 声明类型（委托 / 适配器时就是字段类型本身）。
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

/// payload 子 generator 的数据引用表达式类别。
///
/// 由递归 wire 树在装配期投影得到（不保存 `Wire`/扁平形态本身）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PayloadDataKind {
    /// 包装用户类型（子 generator 槽）。
    WrapperUser,
    /// 包装的 leaf / 借用 leaf。
    WrapperInner,
    /// owned 切片容器。
    OwnedSlice,
    /// 定长数组。
    Array,
    /// 其余容器。
    Plain,
}

/// enum payload 位置的旧路径分支（由递归 wire 树在展开期投影得到）。
///
/// 只在 `encode_` 内部用于复用既有 arm 生成代码；**不是** schema 表示，
/// 不保存任何状态（wire 树仍是唯一表示）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PayloadShapeEnc {
    /// 可即时拷贝的借用 leaf（`&'a str` / `&'a [u8]`）。
    BorrowedLeaf,
    /// 借用容器（拒绝）。
    RejectBorrowed,
    /// leaf（含 owned Bytes）。
    Leaf,
    /// owned 切片容器（仅 newtype payload 走 Bytes 单值）。
    OwnedSlice,
    /// 嵌套序列 / map 序列 / 非 Bytes owned 切片（拒绝）。
    RejectNested,
    /// 裸用户类型 / 包装用户类型。
    User,
}

/// 由 payload 节点投影旧路径分支（`allow_owned_slice` 为 true 时 newtype
/// payload 的 owned 切片走 Bytes 单值，否则归入拒绝分支）。
fn payload_shape_enc_(node: &crate::wire_::Node) -> PayloadShapeEnc {
    if node.borrowed_leaf_().is_some() {
        PayloadShapeEnc::BorrowedLeaf
    } else if node.seq_borrowed_parts_().is_some()
        || node.array_borrowed_parts_().is_some()
        || node.wrapper_borrowed_parts_().is_some()
    {
        PayloadShapeEnc::RejectBorrowed
    } else if node.leaf_kind_().is_some() || node.owned_bytes_() {
        PayloadShapeEnc::Leaf
    } else if node.owned_slice_leaf_parts_().is_some() {
        PayloadShapeEnc::OwnedSlice
    } else if node.owned_slice_parts_().is_some()
        || node.seq_nested_parts_().is_some()
        || node.map_nested_parts_().is_some()
        || node.seq_map_parts_().is_some()
    {
        PayloadShapeEnc::RejectNested
    } else {
        PayloadShapeEnc::User
    }
}

/// 由 payload 节点的结构投影数据引用表达式类别。
fn payload_data_kind_(node: &crate::wire_::Node) -> PayloadDataKind {
    if node.wrapper_user_parts_().is_some() {
        PayloadDataKind::WrapperUser
    } else if node.wrapper_parts_().is_some() {
        PayloadDataKind::WrapperInner
    } else if node.owned_slice_parts_().is_some() {
        PayloadDataKind::OwnedSlice
    } else if node.array_parts_().is_some() {
        PayloadDataKind::Array
    } else {
        PayloadDataKind::Plain
    }
}

/// batch 7（`enum_payload_`）：enum payload 位置的容器子 generator 接线信息。
///
/// 编码侧 payload 位置没有 `WriteFieldBegin` 协议，newtype payload 直接以容器
/// begin 动作开始，tuple 元素 / struct variant 字段各自在自己的状态里构造子
/// generator。新增 `PayloadMachineActive` 状态：机器 `Done` 后由位置相关的收尾
/// 代码推进（newtype → `UnionEnd`；tuple → 下一个元素 / `TupleValue(arity)`；
/// struct 字段 → `FieldEnd` 写 `WriteFieldEnd`），保证每个收尾状态都会推进（避免
/// 死循环）。
struct EnumPayloadMachineEnc {
    /// 所属 payload 位置。
    context_: EnumChildContext,
    /// 扁平序号（状态机按序号分发）。
    ordinal_: usize,
    /// generator 槽 ident（`Option<机器类型>`）。
    machine_slot_: Ident,
    /// 机器类型 tokens。
    machine_ty_: TokenStream2,
    /// 机器定义 tokens。
    definitions_: Vec<TokenStream2>,
    /// 机器生成结果（按位置定制数据表达式后构造）。
    tokens_: crate::enc_machine_::EncMachineTokens,
    /// payload 数据引用表达式类别（决定子 generator 的数据源）。
    data_kind_: PayloadDataKind,
    /// struct variant 字段是 `Option<容器>`（`None` 写显式 null）。
    optional_: bool,
    /// 机器 ctor 的 factory 实参（工厂槽值或 wrapper-user 的子 generator 值）。
    factory_ctor_arg_: Option<TokenStream2>,
    /// 机器用户元素新增的泛型声明（非 wrapper-user 形态）。
    generics_: Vec<TokenStream2>,
    /// 上述泛型的 ident 顺序（注入 generator `impl<...>` 用）。
    generic_idents_: Vec<Ident>,
    /// 机器用户元素工厂槽（parser 字段 + `new_` 形参；wrapper-user 为 `None`）。
    factory_slot_: Option<Ident>,
    /// 工厂泛型 ident。
    factory_generic_: Option<Ident>,
    /// 传给 generator `new_` 的工厂实参（无捕获闭包；wrapper-user 为 `None`）。
    new_param_arg_: Option<TokenStream2>,
}

/// payload 位置的 wire 形态是否由容器子 generator 接管（batch 7 支持面）。
fn enum_payload_machine_eligible_(site: &EnumPayloadSite<'_>) -> bool {
    // 带编码适配器的 payload 是不透明子 generator，不展开 wire。
    if site.adapter_.encode_.is_some() {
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
        // 字段位置 `Option<Box<T>>`（内部 leaf 形态）在编码侧同 struct 字段：
        // 继续走旧扁平路径（`None` 的 null 语义与旧路径一致）。
        return !site.optional;
    }
    false
}

/// 收集 enum payload 位置的容器子 generator（batch 7）。
fn enum_payload_machines_encode_(
    enum_schema: &EnumSchema,
    children: &[EnumChild],
    schema: &TypeSchema,
) -> Result<Vec<EnumPayloadMachineEnc>> {
    let alloc_ctx = crate::schema_::AllocContext::new_(schema);
    let mut machines: Vec<EnumPayloadMachineEnc> = Vec::new();
    let mut ordinal = 0usize;
    for site in enum_payload_sites_(enum_schema) {
        if !enum_payload_machine_eligible_(&site) {
            continue;
        }
        let machine_ordinal = machines.len();
        let context = site.context;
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
                            "内部错误：包装用户 payload 缺少既有用户 generator 槽信息（batch 7 接线不一致）",
                        )
                    })?;
                let child_slot_ident = &child.slot_ident;
                factory_ctor_arg = Some(quote! { self.#child_slot_ident.take() });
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
                    crate::schema_::map_value_ty_(site.ty)
                } else {
                    crate::schema_::seq_user_elem_ty_(site.ty)
                };
                let pair_ident = format_ident!("__PME{}", machine_ordinal);
                let factory_ident = format_ident!("__PMEF{}", machine_ordinal);
                generics.push(quote! {
                    #pair_ident: ::abs_denco::message::TrMessageEncoder<'v>
                });
                generics.push(quote! {
                    #factory_ident: ::core::ops::Fn(
                        &'v #user_ty,
                        &::abs_denco::message::MessageConfig,
                    ) -> #pair_ident
                        + ::core::marker::Copy
                });
                let slot = format_ident!("__pm_factory_{}_", machine_ordinal);
                let user_ty_for_ctor = user_ty.clone();
                factory_slot = Some(slot.clone());
                factory_generic = Some(factory_ident.clone());
                factory_ctor_arg = Some(quote! { self.#slot });
                new_param_arg = Some(quote! {
                    |__elem: &'v #user_ty_for_ctor,
                     __config: &::abs_denco::message::MessageConfig| {
                        __elem.denco_encoder(__config)
                    }
                });
                generic_idents.push(pair_ident.clone());
                generic_idents.push(factory_ident.clone());
                Some((pair_ident, factory_ident))
            }
        } else {
            None
        };
        // 含用户类型但现有 payload 接线不支持的组合：宏期给出明确错误。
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
        let ctx = crate::enc_machine_::EncMachineCtx {
            owner_ident_: &schema.ident,
            tag_width_: schema.tag_width.tokens(),
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: pair.as_ref().map(|(child, factory)| (child, factory)),
        };
        let tokens =
            crate::enc_machine_::emit_enc_machines_(site.node, site.ty, &mut ordinal, &ctx)?;
        machines.push(EnumPayloadMachineEnc {
            context_: context,
            ordinal_: machine_ordinal,
            machine_slot_: format_ident!("__pm_machine_{}_", machine_ordinal),
            machine_ty_: tokens.machine_ty_tokens_(),
            definitions_: tokens.definitions_().to_vec(),
            tokens_: tokens,
            data_kind_: payload_data_kind_(site.node),
            optional_: site.optional,
            factory_ctor_arg_: factory_ctor_arg,
            generics_: generics,
            generic_idents_: generic_idents,
            factory_slot_: factory_slot,
            factory_generic_: factory_generic,
            new_param_arg_: new_param_arg,
        });
    }
    Ok(machines)
}

/// 按 context 查 payload 容器子 generator。
fn enum_payload_machine_for_(
    machines: &[EnumPayloadMachineEnc],
    context: EnumChildContext,
) -> Option<&EnumPayloadMachineEnc> {
    machines.iter().find(|machine| machine.context_ == context)
}

/// payload 容器子 generator 的数据引用表达式（`binding` 是 `&'v payload`）。
fn enum_payload_machine_data_expr_(
    data_kind: PayloadDataKind,
    binding: &TokenStream2,
) -> TokenStream2 {
    match data_kind {
        // 单值包装在 wire 上就是内部值本身：`Box<T>` / `Box<[T]>` 一次解引用。
        PayloadDataKind::WrapperUser => quote! { () },
        PayloadDataKind::WrapperInner | PayloadDataKind::OwnedSlice => {
            quote! { (&**#binding) }
        }
        // 定长数组的 generator 数据源是 `&'v [E]`。
        PayloadDataKind::Array => quote! { (&(#binding)[..]) },
        PayloadDataKind::Plain => quote! { #binding },
    }
}

/// 生成「构造 payload 子 generator 并返回首个动作」的代码块（以 `return` 结束）。
fn build_enum_payload_machine_begin_block_(
    machine: &EnumPayloadMachineEnc,
    state_ident: &Ident,
    binding: &TokenStream2,
) -> TokenStream2 {
    let ordinal = machine.ordinal_;
    let machine_slot = &machine.machine_slot_;
    let data_expr = enum_payload_machine_data_expr_(machine.data_kind_, binding);
    let factory_expr = machine
        .factory_ctor_arg_
        .clone()
        .unwrap_or_else(|| quote! { () });
    let ctor = machine
        .tokens_
        .machine_ctor_expr_(&crate::enc_machine_::EncMachineCtorArgs {
            data_: data_expr,
            config_: quote! { self.config_.clone() },
            factory_: factory_expr,
        });
    quote! {
        let mut __machine = #ctor;
        let __action = __machine.next();
        self.#machine_slot = ::core::option::Option::Some(__machine);
        self.state_ = #state_ident::PayloadMachineActive(#ordinal);
        return __action;
    }
}

/// 生成 payload 子 generator 的 `next()` 推进 arm（`Done` 后执行 `after` 并继续）。
///
/// `after` 只负责设置收尾状态（不 `continue`），arm 末尾统一 `continue;`，因此
/// 每个「机器 Done → 收尾状态」都会推进状态，不会死循环。
fn build_enum_payload_machine_active_arm_(
    machine: &EnumPayloadMachineEnc,
    state_ident: &Ident,
    after: &TokenStream2,
) -> TokenStream2 {
    let ordinal = machine.ordinal_;
    let machine_slot = &machine.machine_slot_;
    quote! {
        #ordinal => {
            let __action = match self.#machine_slot.as_mut() {
                ::core::option::Option::Some(__machine) => __machine.next(),
                ::core::option::Option::None => {
                    self.state_ = #state_ident::Done;
                    return ::abs_denco::message::EncodeAction::Done;
                }
            };
            if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                let _ = self.#machine_slot.take();
                #after
                continue;
            }
            return __action;
        }
    }
}

/// 生成 payload 子 generator 的 ack 转发 arm。
fn build_enum_payload_machine_ack_arm_(machine: &EnumPayloadMachineEnc) -> TokenStream2 {
    let ordinal = machine.ordinal_;
    let machine_slot = &machine.machine_slot_;
    quote! {
        #ordinal => {
            if let ::core::option::Option::Some(__machine) = self.#machine_slot.as_mut() {
                __machine.ack(__ack);
            }
        }
    }
}

/// 收集 enum 各 variant 里的嵌套用户类型 payload（含 `Box<T>` 等单值包装容器）。
///
/// batch 7 起用户元素数组 / owned 切片改由容器子 generator 接管，不再在这里
/// 收集，也不再在收集阶段报宏期错误；其余形态的门禁保持不变。
fn enum_children_(enum_schema: &EnumSchema) -> Result<Vec<EnumChild>> {
    let mut children: Vec<EnumChild> = Vec::new();
    for site in enum_payload_sites_(enum_schema) {
        if let Some(adapter) = &site.adapter_.encode_ {
            let ordinal = children.len();
            children.push(EnumChild {
                context: site.context,
                slot_ident: format_ident!("__child_{}_", ordinal),
                generic_ident: format_ident!("__G{}", ordinal),
                optional: false,
                delegate: false,
                adapter_: Some(adapter.clone()),
                user_ty: site.ty.clone(),
            });
            continue;
        }
        if site.node.is_delegate_() {
            let ordinal = children.len();
            children.push(EnumChild {
                context: site.context,
                slot_ident: format_ident!("__child_{}_", ordinal),
                generic_ident: format_ident!("__G{}", ordinal),
                optional: site.optional,
                delegate: true,
                adapter_: None,
                user_ty: site.ty.clone(),
            });
            continue;
        }
        if site.node.is_user_() || site.node.wrapper_user_parts_().is_some() {
            // 裸用户类型 / 包装用户类型：复用既有子 generator 泛型与槽。
        } else if site.node.array_user_parts_().is_some()
            || site.node.owned_slice_user_parts_().is_some()
        {
            // batch 7：用户元素数组 / owned 切片改由容器子 generator 接管。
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
        }
        let ordinal = children.len();
        children.push(EnumChild {
            context: site.context,
            slot_ident: format_ident!("__child_{}_", ordinal),
            generic_ident: format_ident!("__G{}", ordinal),
            optional: site.optional,
            delegate: false,
            adapter_: None,
            user_ty: site.ty.clone(),
        });
    }
    Ok(children)
}

/// 生成 enum generator 的状态机与 `denco_encoder` 入口。
fn expand_enum_encode_(schema: &TypeSchema, enum_schema: &EnumSchema) -> Result<TokenStream2> {
    let ident = &schema.ident;
    let encoder_ident = format_ident!("__DencoEncode{}", ident);
    let state_ident = format_ident!("__DencoEncode{}State", ident);
    let tag_width = schema.tag_width.tokens();
    let encoder_name = &schema.encoder_name;
    let self_ty = schema.self_ty_tokens_();
    let user_encode_params = schema.encode_impl_params_();
    let user_generic_args = schema.generic_args_();
    let use_tokens = if user_generic_args.is_empty() {
        quote! { 'v }
    } else {
        quote! { 'v, #(#user_generic_args),* }
    };
    let delegate_bounds = delegate_encode_bounds_(schema);
    let mut machine_predicates = schema.machine_where_predicates_();
    machine_predicates.extend(delegate_bounds.iter().cloned());
    let machine_where = schema_::where_tokens_(&machine_predicates);
    let mut entry_predicates = schema.user_where_predicates_();
    entry_predicates.extend(delegate_bounds);
    let entry_where = schema_::where_tokens_(&entry_predicates);
    let tr_encode_impl = build_tr_encode_impl_(schema);
    let variants = &enum_schema.variants;
    let children = enum_children_(enum_schema)?;

    let generic_params: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let generic = &child.generic_ident;
            quote! { #generic: ::abs_denco::message::TrMessageEncoder<'v> }
        })
        .collect();
    let generic_idents: Vec<&Ident> = children.iter().map(|child| &child.generic_ident).collect();
    let child_slot_decls: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            let generic = &child.generic_ident;
            quote! { #slot: ::core::option::Option<#generic>, }
        })
        .collect();
    let child_params: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            let generic = &child.generic_ident;
            quote! { #slot: ::core::option::Option<#generic> }
        })
        .collect();
    let child_inits: Vec<TokenStream2> = children
        .iter()
        .map(|child| {
            let slot = &child.slot_ident;
            quote! { #slot, }
        })
        .collect();
    let child_ctor_args: Vec<TokenStream2> = children
        .iter()
        .map(|child| enum_child_ctor_arg_(ident, variants, child))
        .collect();
    // batch 7 起 payload 容器全部由容器子 generator 接管，旧的 payload 序列 /
    // map 专用状态机不再收集；旧状态与 arm 的删除由 S3 CP2 处理。
    let payload_machines = enum_payload_machines_encode_(enum_schema, &children, schema)?;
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
    let payload_machine_new_param_args: Vec<TokenStream2> = payload_machines
        .iter()
        .filter_map(|machine| machine.new_param_arg_.clone())
        .collect();
    let mut payload_machine_active_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_machine_ack_arms: Vec<TokenStream2> = Vec::new();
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
    let all_child_slot_decls: Vec<TokenStream2> = child_slot_decls
        .iter()
        .cloned()
        .chain(payload_machine_slot_decls.iter().cloned())
        .chain(payload_machine_factory_decls.iter().cloned())
        .collect();
    let all_child_params: Vec<TokenStream2> = child_params
        .iter()
        .cloned()
        .chain(payload_machine_factory_params.iter().cloned())
        .collect();
    let all_child_inits: Vec<TokenStream2> = child_inits
        .iter()
        .cloned()
        .chain(payload_machine_slot_inits.iter().cloned())
        .chain(payload_machine_factory_inits.iter().cloned())
        .collect();
    let all_child_ctor_args: Vec<TokenStream2> = child_ctor_args
        .iter()
        .cloned()
        .chain(payload_machine_new_param_args.iter().cloned())
        .collect();

    let mut variant_index_arms: Vec<TokenStream2> = Vec::new();
    let mut variant_head_arms: Vec<TokenStream2> = Vec::new();
    let mut variant_tag_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_arms: Vec<TokenStream2> = Vec::new();
    let mut tuple_arms: Vec<TokenStream2> = Vec::new();
    let mut fields_arms: Vec<TokenStream2> = Vec::new();
    let mut field_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut field_end_arms: Vec<TokenStream2> = Vec::new();
    let mut child_payload_arms: Vec<TokenStream2> = Vec::new();
    let mut child_tuple_arms: Vec<TokenStream2> = Vec::new();
    let mut child_struct_arms: Vec<TokenStream2> = Vec::new();
    let mut child_payload_ack_arms: Vec<TokenStream2> = Vec::new();
    let mut child_tuple_ack_arms: Vec<TokenStream2> = Vec::new();
    let mut child_struct_begin_ack_arms: Vec<TokenStream2> = Vec::new();
    let mut child_struct_active_ack_arms: Vec<TokenStream2> = Vec::new();

    let child_slot_for = |context: EnumChildContext| -> Option<&Ident> {
        children
            .iter()
            .find(|child| child.context == context)
            .map(|child| &child.slot_ident)
    };

    for (variant_index, variant) in variants.iter().enumerate() {
        let variant_ident = &variant.ident;
        let bindings = variant_bindings_(ident, variant);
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
        let has_payload = !matches!(&variant.shape, VariantShape::Unit);
        variant_head_arms.push(quote! {
            #variant_index => ::abs_denco::message::EncodeAction::WriteEnumHead {
                has_payload: #has_payload,
            },
        });
        variant_tag_arms.push(quote! {
            #variant_index => {
                self.state_ = #state_ident::Payload(#variant_index);
                return ::abs_denco::message::EncodeAction::WriteVariantTag {
                    tag: #variant_tag,
                    width: __tag_width,
                    name: #variant_name,
                };
            }
        });
        match &variant.shape {
            VariantShape::Unit => {
                payload_arms.push(quote! {
                    #variant_index => {
                        #bindings
                        self.state_ = #state_ident::UnionEnd;
                        return ::abs_denco::message::EncodeAction::WriteValue {
                            kind: ::abs_denco::message::TokenKind::Unit,
                            value: ::abs_denco::message::EncodeValue::Null,
                        };
                    }
                });
            }
            VariantShape::Newtype(element) => {
                if let Some(machine) = enum_payload_machine_for_(
                    &payload_machines,
                    EnumChildContext::Newtype(variant_index),
                ) {
                    let binding = quote! { __inner };
                    let begin =
                        build_enum_payload_machine_begin_block_(machine, &state_ident, &binding);
                    payload_arms.push(quote! {
                        #variant_index => {
                            #bindings
                            #begin
                        }
                    });
                    let after = quote! { self.state_ = #state_ident::UnionEnd; };
                    payload_machine_active_arms.push(build_enum_payload_machine_active_arm_(
                        machine,
                        &state_ident,
                        &after,
                    ));
                    payload_machine_ack_arms.push(build_enum_payload_machine_ack_arm_(machine));
                    continue;
                }
                // 编码适配器 payload：不透明子 generator（与 `PayloadShapeEnc::User`
                // 相同的转发结构），不展开自身 wire。
                if element.adapter_.encode_.is_some() {
                    let context = EnumChildContext::Newtype(variant_index);
                    let slot = child_slot_for(context).expect("嵌套子槽必须存在");
                    payload_arms.push(quote! {
                        #variant_index => {
                            #bindings
                            let _ = __inner;
                            self.state_ = #state_ident::ChildPayload(#variant_index);
                            let _ = &self.#slot;
                        }
                    });
                    child_payload_arms.push(quote! {
                        #variant_index => {
                            let __action = match self.#slot.as_mut() {
                                ::core::option::Option::Some(__child) => __child.next(),
                                ::core::option::Option::None => {
                                    return ::abs_denco::message::EncodeAction::Done;
                                }
                            };
                            if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                                self.state_ = #state_ident::UnionEnd;
                                continue;
                            }
                            return __action;
                        }
                    });
                    child_payload_ack_arms.push(quote! {
                        #variant_index => {
                            if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                                __child.ack(__ack);
                            }
                        }
                    });
                    continue;
                }
                match payload_shape_enc_(&element.node) {
                    // P3-5c：newtype payload 是可即时拷贝的借用 leaf。
                    PayloadShapeEnc::BorrowedLeaf => {
                        let elem = element
                            .node
                            .borrowed_leaf_()
                            .expect("借用 leaf 形态必须可识别");
                        let kind = elem.leaf_kind_();
                        let kind_tokens = kind.token_kind();
                        let value_expr = leaf_payload_from_ref_(kind, quote! { __inner });
                        payload_arms.push(quote! {
                            #variant_index => {
                                #bindings
                                self.state_ = #state_ident::UnionEnd;
                                return ::abs_denco::message::EncodeAction::WriteValue {
                                    kind: #kind_tokens,
                                    value: #value_expr,
                                };
                            }
                        });
                    }
                    PayloadShapeEnc::RejectBorrowed => {
                        return Err(Error::new_spanned(
                            &element.ty,
                            "denco derive 暂不支持 enum payload 的借用容器（`Vec<&'a str>` 等 payload 留后续阶段；`&'a str` / `&'a [u8]` payload 已支持）",
                        ));
                    }
                    PayloadShapeEnc::Leaf => {
                        let kind = element.node.leaf_kind_().unwrap_or(LeafKind::Bytes);
                        let kind_tokens = kind.token_kind();
                        let value_expr = if kind == LeafKind::Unit {
                            quote! { ::abs_denco::message::EncodeValue::Null }
                        } else {
                            leaf_payload_from_ref_(kind, quote! { __inner })
                        };
                        payload_arms.push(quote! {
                            #variant_index => {
                                #bindings
                                self.state_ = #state_ident::UnionEnd;
                                return ::abs_denco::message::EncodeAction::WriteValue {
                                    kind: #kind_tokens,
                                    value: #value_expr,
                                };
                            }
                        });
                    }
                    PayloadShapeEnc::RejectNested => {
                        return Err(Error::new_spanned(
                            &element.ty,
                            "denco derive 暂不支持 enum newtype payload 为固定数组/切片/owned 切片/嵌套序列/map 序列（当前 payload 容器支持 Vec/序列容器、自由 map 与 Box/Rc/Arc 包装容器）",
                        ));
                    }
                    // `Box<[u8]>` 等 owned 切片映射 Bytes 单值（其它元素形态由
                    // 容器子机接管）。
                    PayloadShapeEnc::OwnedSlice => {
                        let kind = element
                            .node
                            .owned_slice_leaf_parts_()
                            .map_or(LeafKind::Bytes, |(_, kind)| kind);
                        if kind != LeafKind::Bytes {
                            return Err(Error::new_spanned(
                                &element.ty,
                                "内部错误：非 Bytes 的 owned 切片 payload 应由容器子机接管",
                            ));
                        }
                        payload_arms.push(quote! {
                            #variant_index => {
                                #bindings
                                self.state_ = #state_ident::UnionEnd;
                                return ::abs_denco::message::EncodeAction::WriteValue {
                                    kind: ::abs_denco::message::TokenKind::Bytes,
                                    value: ::abs_denco::message::EncodeValue::Bytes(
                                        &**__inner,
                                    ),
                                };
                            }
                        });
                    }
                    PayloadShapeEnc::User => {
                        let context = EnumChildContext::Newtype(variant_index);
                        let slot = child_slot_for(context).expect("嵌套子槽必须存在");
                        payload_arms.push(quote! {
                            #variant_index => {
                                #bindings
                                let _ = __inner;
                                self.state_ = #state_ident::ChildPayload(#variant_index);
                                let _ = &self.#slot;
                            }
                        });
                        child_payload_arms.push(quote! {
                            #variant_index => {
                                let __action = match self.#slot.as_mut() {
                                    ::core::option::Option::Some(__child) => __child.next(),
                                    ::core::option::Option::None => {
                                        return ::abs_denco::message::EncodeAction::Done;
                                    }
                                };
                                if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                                    self.state_ = #state_ident::UnionEnd;
                                    continue;
                                }
                                return __action;
                            }
                        });
                        child_payload_ack_arms.push(quote! {
                            #variant_index => {
                                if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                                    __child.ack(__ack);
                                }
                            }
                        });
                    }
                }
            }
            VariantShape::Tuple(elements) => {
                let arity = elements.len();
                payload_arms.push(quote! {
                    #variant_index => {
                        #bindings
                        self.state_ = #state_ident::TupleValue(#variant_index, 0usize);
                        return ::abs_denco::message::EncodeAction::WriteSeqBegin { count: #arity };
                    }
                });
                let mut element_arms: Vec<TokenStream2> = Vec::new();
                for (element_index, element) in elements.iter().enumerate() {
                    // 编码适配器元素：不透明子 generator。
                    if element.adapter_.encode_.is_some() {
                        let context = EnumChildContext::Tuple(variant_index, element_index);
                        let slot = child_slot_for(context).expect("嵌套子槽必须存在");
                        element_arms.push(quote! {
                            #element_index => {
                                #bindings
                                let _ = &self.#slot;
                                self.state_ = #state_ident::ChildTuple(#variant_index, #element_index);
                                continue;
                            }
                        });
                        child_tuple_arms.push(quote! {
                            (#variant_index, #element_index) => {
                                let __action = match self.#slot.as_mut() {
                                    ::core::option::Option::Some(__child) => __child.next(),
                                    ::core::option::Option::None => {
                                        return ::abs_denco::message::EncodeAction::Done;
                                    }
                                };
                                if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                                    self.state_ = #state_ident::TupleValue(
                                        #variant_index,
                                        #element_index + 1usize,
                                    );
                                    continue;
                                }
                                return __action;
                            }
                        });
                        child_tuple_ack_arms.push(quote! {
                            (#variant_index, #element_index) => {
                                if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                                    __child.ack(__ack);
                                }
                            }
                        });
                        continue;
                    }
                    if let Some(machine) = enum_payload_machine_for_(
                        &payload_machines,
                        EnumChildContext::Tuple(variant_index, element_index),
                    ) {
                        let binding = format_ident!("__e{}", element_index);
                        let binding_tokens = quote! { #binding };
                        let begin = build_enum_payload_machine_begin_block_(
                            machine,
                            &state_ident,
                            &binding_tokens,
                        );
                        element_arms.push(quote! {
                            #element_index => {
                                #bindings
                                #begin
                            }
                        });
                        let after = quote! {
                            self.state_ = #state_ident::TupleValue(
                                #variant_index,
                                #element_index + 1usize,
                            );
                        };
                        payload_machine_active_arms.push(build_enum_payload_machine_active_arm_(
                            machine,
                            &state_ident,
                            &after,
                        ));
                        payload_machine_ack_arms.push(build_enum_payload_machine_ack_arm_(machine));
                        continue;
                    }
                    match payload_shape_enc_(&element.node) {
                        // P3-5c：tuple payload 元素是可即时拷贝的借用 leaf。
                        PayloadShapeEnc::BorrowedLeaf => {
                            let elem = element
                                .node
                                .borrowed_leaf_()
                                .expect("借用 leaf 形态必须可识别");
                            let kind = elem.leaf_kind_();
                            let kind_tokens = kind.token_kind();
                            let binding = format_ident!("__e{}", element_index);
                            let value_expr = leaf_payload_from_ref_(kind, quote! { #binding });
                            element_arms.push(quote! {
                                #element_index => {
                                    #bindings
                                    self.state_ = #state_ident::TupleValue(
                                        #variant_index,
                                        #element_index + 1usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteValue {
                                        kind: #kind_tokens,
                                        value: #value_expr,
                                    };
                                }
                            });
                        }
                        PayloadShapeEnc::RejectBorrowed => {
                            return Err(Error::new_spanned(
                                &element.ty,
                                "denco derive 暂不支持 enum payload 的借用容器（`Vec<&'a str>` 等 payload 留后续阶段；`&'a str` / `&'a [u8]` payload 已支持）",
                            ));
                        }
                        PayloadShapeEnc::Leaf => {
                            let kind = element.node.leaf_kind_().unwrap_or(LeafKind::Bytes);
                            let kind_tokens = kind.token_kind();
                            let binding = format_ident!("__e{}", element_index);
                            let value_expr = if kind == LeafKind::Unit {
                                quote! { ::abs_denco::message::EncodeValue::Null }
                            } else {
                                leaf_payload_from_ref_(kind, quote! { #binding })
                            };
                            element_arms.push(quote! {
                                #element_index => {
                                    #bindings
                                    self.state_ = #state_ident::TupleValue(#variant_index, #element_index + 1usize);
                                    return ::abs_denco::message::EncodeAction::WriteValue {
                                        kind: #kind_tokens,
                                        value: #value_expr,
                                    };
                                }
                            });
                        }
                        PayloadShapeEnc::RejectNested => {
                            return Err(Error::new_spanned(
                                &element.ty,
                                "denco derive 暂不支持 tuple variant 元素为固定数组/owned 切片/借用容器/嵌套序列/map 序列（当前 payload 支持 Vec/序列容器、自由 map、Box/Rc/Arc 包装与借用 leaf/借用切片）",
                            ));
                        }
                        PayloadShapeEnc::User => {
                            let context = EnumChildContext::Tuple(variant_index, element_index);
                            let slot = child_slot_for(context).expect("嵌套子槽必须存在");
                            element_arms.push(quote! {
                                #element_index => {
                                    #bindings
                                    let _ = &self.#slot;
                                    self.state_ = #state_ident::ChildTuple(#variant_index, #element_index);
                                    continue;
                                }
                            });
                            child_tuple_arms.push(quote! {
                                (#variant_index, #element_index) => {
                                    let __action = match self.#slot.as_mut() {
                                        ::core::option::Option::Some(__child) => __child.next(),
                                        ::core::option::Option::None => {
                                            return ::abs_denco::message::EncodeAction::Done;
                                        }
                                    };
                                    if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                                        self.state_ = #state_ident::TupleValue(
                                            #variant_index,
                                            #element_index + 1usize,
                                        );
                                        continue;
                                    }
                                    return __action;
                                }
                            });
                            child_tuple_ack_arms.push(quote! {
                                (#variant_index, #element_index) => {
                                    if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                                        __child.ack(__ack);
                                    }
                                }
                            });
                        }
                        // 其余容器形态（batch 7）已由 payload 子机接管，不会走到这里。
                        _ => {}
                    }
                }
                tuple_arms.push(quote! {
                    #variant_index => {
                        #bindings
                        match __offset {
                            #(#element_arms)*
                            _ => {
                                self.state_ = #state_ident::UnionEnd;
                                return ::abs_denco::message::EncodeAction::WriteSeqEnd;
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
                        return ::abs_denco::message::EncodeAction::WriteStructBegin {
                            count: __count,
                            key_width: __tag_width,
                        };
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
                    // 编码适配器字段：不透明子 generator。
                    if field.adapter_.encode_.is_some() {
                        let context = EnumChildContext::StructField(variant_index, field_index);
                        let slot = child_slot_for(context).expect("嵌套子槽必须存在");
                        dispatch_arms.push(quote! {
                            #field_index => {
                                let _ = &self.#slot;
                                self.state_ = #state_ident::ChildStructBegin(
                                    #variant_index,
                                    #field_index,
                                );
                                return ::abs_denco::message::EncodeAction::WriteFieldBegin {
                                    field: #field_ref,
                                    key_width: __tag_width,
                                };
                            }
                        });
                        child_struct_begin_ack_arms.push(quote! {
                            (#variant_index, #field_index) => {
                                if matches!(__ack, ::abs_denco::message::EncodeAck::FieldBegin) {
                                    self.state_ = #state_ident::ChildStructActive(
                                        #variant_index,
                                        #field_index,
                                    );
                                }
                            }
                        });
                        child_struct_arms.push(quote! {
                            (#variant_index, #field_index) => {
                                let __action = match self.#slot.as_mut() {
                                    ::core::option::Option::Some(__child) => __child.next(),
                                    ::core::option::Option::None => {
                                        return ::abs_denco::message::EncodeAction::Done;
                                    }
                                };
                                if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                                    self.state_ = #state_ident::Fields(
                                        #variant_index,
                                        #field_index + 1usize,
                                    );
                                    continue;
                                }
                                return __action;
                            }
                        });
                        child_struct_active_ack_arms.push(quote! {
                            (#variant_index, #field_index) => {
                                if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                                    __child.ack(__ack);
                                }
                            }
                        });
                        continue;
                    }
                    if let Some(machine) = enum_payload_machine_for_(
                        &payload_machines,
                        EnumChildContext::StructField(variant_index, field_index),
                    ) {
                        dispatch_arms.push(quote! {
                            #field_index => {
                                self.state_ = #state_ident::FieldBegin(
                                    #variant_index,
                                    #field_index,
                                );
                                return ::abs_denco::message::EncodeAction::WriteFieldBegin {
                                    field: #field_ref,
                                    key_width: __tag_width,
                                };
                            }
                        });
                        let begin = if machine.optional_ {
                            let inner_binding = quote! { __inner };
                            let begin_inner = build_enum_payload_machine_begin_block_(
                                machine,
                                &state_ident,
                                &inner_binding,
                            );
                            quote! {
                                #bindings
                                match #binding.as_ref() {
                                    ::core::option::Option::Some(__inner) => {
                                        #begin_inner
                                    }
                                    ::core::option::Option::None => {
                                        self.state_ = #state_ident::FieldEnd(
                                            #variant_index,
                                            #field_index,
                                        );
                                        return ::abs_denco::message::EncodeAction::WriteValue {
                                            kind: ::abs_denco::message::TokenKind::Unit,
                                            value: ::abs_denco::message::EncodeValue::Null,
                                        };
                                    }
                                }
                            }
                        } else {
                            let binding_tokens = quote! { #binding };
                            let begin_inner = build_enum_payload_machine_begin_block_(
                                machine,
                                &state_ident,
                                &binding_tokens,
                            );
                            quote! {
                                #bindings
                                #begin_inner
                            }
                        };
                        field_begin_arms.push(quote! {
                            (#variant_index, #field_index) => { #begin }
                        });
                        let after = quote! {
                            self.state_ = #state_ident::FieldEnd(
                                #variant_index,
                                #field_index,
                            );
                        };
                        payload_machine_active_arms.push(build_enum_payload_machine_active_arm_(
                            machine,
                            &state_ident,
                            &after,
                        ));
                        field_end_arms.push(quote! {
                            (#variant_index, #field_index) => {
                                #bindings
                                self.state_ = #state_ident::Fields(
                                    #variant_index,
                                    #field_index + 1usize,
                                );
                                return ::abs_denco::message::EncodeAction::WriteFieldEnd;
                            }
                        });
                        payload_machine_ack_arms.push(build_enum_payload_machine_ack_arm_(machine));
                        continue;
                    }
                    match payload_shape_enc_(&field.node) {
                        // P3-5c：struct variant 字段是可即时拷贝的借用 leaf
                        // （`V { text: &'a str }`，含 `Option<&'a str>`）。
                        PayloadShapeEnc::BorrowedLeaf => {
                            let elem = field
                                .node
                                .borrowed_leaf_()
                                .expect("借用 leaf 形态必须可识别");
                            let kind = elem.leaf_kind_();
                            let kind_tokens = kind.token_kind();
                            let value_expr = if field.presence == Presence::Optional {
                                let payload_expr = leaf_payload_from_ref_(kind, quote! { __inner });
                                quote! {
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__inner) => #payload_expr,
                                        ::core::option::Option::None => {
                                            ::abs_denco::message::EncodeValue::Null
                                        }
                                    }
                                }
                            } else {
                                leaf_payload_from_ref_(kind, quote! { (&**#binding) })
                            };
                            dispatch_arms.push(quote! {
                                #field_index => {
                                    self.state_ = #state_ident::Fields(
                                        #variant_index,
                                        #field_index + 1usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteField {
                                        field: #field_ref,
                                        key_width: __tag_width,
                                        kind: #kind_tokens,
                                        value: #value_expr,
                                    };
                                }
                            });
                        }
                        PayloadShapeEnc::RejectBorrowed => {
                            return Err(Error::new_spanned(
                                &field.ty,
                                "denco derive 暂不支持 enum struct variant 字段的借用容器（`Vec<&'a str>` 等字段留后续阶段；`&'a str` / `&'a [u8]` 已支持）",
                            ));
                        }
                        PayloadShapeEnc::RejectNested => {
                            return Err(Error::new_spanned(
                                &field.ty,
                                "denco derive 暂不支持 struct variant 字段为固定数组/owned 切片/借用容器/嵌套序列/map 序列（当前 payload 支持 Vec/序列容器、自由 map、Box/Rc/Arc 包装与借用 leaf/借用切片）",
                            ));
                        }
                        PayloadShapeEnc::Leaf => {
                            let kind = field.node.leaf_kind_().unwrap_or(LeafKind::Bytes);
                            let value_expr = leaf_payload_from_ref_(kind, quote! { #binding });
                            dispatch_arms.push(quote! {
                                #field_index => {
                                    self.state_ = #state_ident::Fields(#variant_index, #field_index + 1usize);
                                    return ::abs_denco::message::EncodeAction::WriteField {
                                        field: #field_ref,
                                        key_width: __tag_width,
                                        kind: #kind_tokens,
                                        value: #value_expr,
                                    };
                                }
                            });
                        }
                        PayloadShapeEnc::User => {
                            let context = EnumChildContext::StructField(variant_index, field_index);
                            let slot = child_slot_for(context).expect("嵌套子槽必须存在");
                            dispatch_arms.push(quote! {
                                #field_index => {
                                    let _ = &self.#slot;
                                    self.state_ = #state_ident::ChildStructBegin(
                                        #variant_index,
                                        #field_index,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteFieldBegin {
                                        field: #field_ref,
                                        key_width: __tag_width,
                                    };
                                }
                            });
                            child_struct_begin_ack_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    if matches!(__ack, ::abs_denco::message::EncodeAck::FieldBegin) {
                                        self.state_ = #state_ident::ChildStructActive(
                                            #variant_index,
                                            #field_index,
                                        );
                                    }
                                }
                            });
                            child_struct_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    let __action = match self.#slot.as_mut() {
                                        ::core::option::Option::Some(__child) => __child.next(),
                                        ::core::option::Option::None => {
                                            return ::abs_denco::message::EncodeAction::Done;
                                        }
                                    };
                                    if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                                        self.state_ = #state_ident::Fields(
                                            #variant_index,
                                            #field_index + 1usize,
                                        );
                                        continue;
                                    }
                                    return __action;
                                }
                            });
                            child_struct_active_ack_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                                        __child.ack(__ack);
                                    }
                                }
                            });
                        }
                        // 其余容器形态（batch 7）已由 payload 子机接管，不会走到这里。
                        _ => {}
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
                        return match __field_index {
                            #(#dispatch_arms)*
                            _ => {
                                self.state_ = #state_ident::UnionEnd;
                                ::abs_denco::message::EncodeAction::WriteStructEnd
                            }
                        };
                    }
                });
            }
        }
    }

    // payload 容器状态机分支。

    let encode_generic_params: Vec<TokenStream2> = user_encode_params
        .iter()
        .cloned()
        .chain(all_generic_params.iter().cloned())
        .collect();
    let encode_generic_args: Vec<TokenStream2> = user_generic_args
        .iter()
        .cloned()
        .chain(all_generic_idents.iter().map(|ident| quote! { #ident }))
        .collect();

    Ok(quote! {
        #(#payload_machine_definitions)*

        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum #state_ident {
            Start,
            VariantTag(usize),
            Payload(usize),
            /// batch 7：payload 容器子 generator 正在输出（`Done` 后按位置收尾）。
            PayloadMachineActive(usize),
            TupleValue(usize, usize),
            Fields(usize, usize),
            FieldBegin(usize, usize),
            FieldEnd(usize, usize),
            ChildPayload(usize),
            ChildTuple(usize, usize),
            ChildStructBegin(usize, usize),
            ChildStructActive(usize, usize),
            UnionEnd,
            Done,
        }

        #[allow(non_camel_case_types)]
        struct #encoder_ident<'v, #(#encode_generic_params),*> #machine_where {
            value_: &'v #self_ty,
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            variant_: usize,
            #(#all_child_slot_decls)*
        }

        impl<'v, #(#encode_generic_params),*> #encoder_ident<'v, #(#encode_generic_args),*>
        #machine_where
        {
            #[allow(clippy::too_many_arguments)]
            fn new_(
                __value: &'v #self_ty,
                config: ::abs_denco::message::MessageConfig,
                #(#all_child_params),*
            ) -> Self {
                let __variant = match __value {
                    #(#variant_index_arms)*
                };
                #encoder_ident {
                    value_: __value,
                    config_: config,
                    state_: #state_ident::Start,
                    variant_: __variant,
                    #(#all_child_inits)*
                }
            }
        }

        #[automatically_derived]
        impl<'v, #(#encode_generic_params),*> ::abs_denco::message::TrMessageEncoder<'v>
            for #encoder_ident<'v, #(#encode_generic_args),*>
        #machine_where
        {
            type Value = #self_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                use ::abs_denco::message::EncodeAction;
                let __value = self.value_;
                let __tag_width =
                    <Self as ::abs_denco::message::TrMessageEncoder<'v>>::TAG_WIDTH;
                loop {
                    match self.state_ {
                        #state_ident::Start => {
                            self.state_ = #state_ident::VariantTag(self.variant_);
                            return match self.variant_ {
                                #(#variant_head_arms)*
                                _ => EncodeAction::Done,
                            };
                        }
                        #state_ident::VariantTag(__variant) => match __variant {
                            #(#variant_tag_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::Payload(__variant) => match __variant {
                            #(#payload_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::PayloadMachineActive(__ordinal) => match __ordinal {
                            #(#payload_machine_active_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::TupleValue(__variant, __offset) => {
                            match __variant {
                                #(#tuple_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::Fields(__variant, __cursor) => match __variant {
                            #(#fields_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::FieldBegin(__variant, __field) => {
                            match (__variant, __field) {
                                #(#field_begin_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::FieldEnd(__variant, __field) => {
                            match (__variant, __field) {
                                #(#field_end_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::ChildPayload(__variant) => match __variant {
                            #(#child_payload_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::ChildTuple(__variant, __element) => {
                            match (__variant, __element) {
                                #(#child_tuple_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::ChildStructBegin(__variant, __field) => {
                            let _ = (__variant, __field);
                            self.state_ = #state_ident::ChildStructActive(__variant, __field);
                            continue;
                        }
                        #state_ident::ChildStructActive(__variant, __field) => {
                            match (__variant, __field) {
                                #(#child_struct_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::UnionEnd => {
                            self.state_ = #state_ident::Done;
                            return EncodeAction::WriteEnumEnd;
                        }
                        #state_ident::Done => return EncodeAction::Done,
                    }
                }
            }

            fn ack(&mut self, __ack: ::abs_denco::message::EncodeAck) {
                match self.state_ {
                    #state_ident::PayloadMachineActive(__ordinal) => match __ordinal {
                        #(#payload_machine_ack_arms)*
                        _ => {}
                    },
                    #state_ident::ChildPayload(__variant) => match __variant {
                        #(#child_payload_ack_arms)*
                        _ => {}
                    },
                    #state_ident::ChildTuple(__variant, __element) => {
                        match (__variant, __element) {
                            #(#child_tuple_ack_arms)*
                            _ => {}
                        }
                    }
                    #state_ident::ChildStructBegin(__variant, __field) => {
                        match (__variant, __field) {
                            #(#child_struct_begin_ack_arms)*
                            _ => {}
                        }
                    }
                    #state_ident::ChildStructActive(__variant, __field) => {
                        match (__variant, __field) {
                            #(#child_struct_active_ack_arms)*
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }

        impl<#(#user_encode_params),*> #self_ty
        #entry_where
        {
            /// 构造借用 `self` 的格式无关编码 generator。
            ///
            /// `config` 为复合层消息策略（`Option` 表示决定 `None` 字段是否
            /// 省略；编码侧由 generator 执行）。
            #[automatically_derived]
            pub fn #encoder_name<'v>(
                &'v self,
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageEncoder<'v, Value = Self> + use<#use_tokens> {
                #encoder_ident::new_(self, *config, #(#all_child_ctor_args),*)
            }
        }

        #tr_encode_impl
    })
}

/// 生成 enum 嵌套子 generator 的构造实参（不匹配的 variant 传 `None`）。
fn enum_child_ctor_arg_(
    ident: &Ident,
    variants: &[VariantSchema],
    child: &EnumChild,
) -> TokenStream2 {
    match child.context {
        EnumChildContext::Newtype(variant_index) => {
            let variant = &variants[variant_index];
            let variant_ident = &variant.ident;
            if let Some(adapter) = &child.adapter_ {
                let user_ty = &child.user_ty;
                return quote! {
                    match self {
                        #ident::#variant_ident(__inner) => {
                            ::core::option::Option::Some(
                                <#adapter as ::abs_denco::message::TrEncode<#user_ty>>::encoder_with_ctx(
                                    __inner,
                                    *config,
                                ),
                            )
                        }
                        _ => ::core::option::Option::None,
                    }
                };
            }
            if child.delegate {
                let user_ty = &child.user_ty;
                return quote! {
                    match self {
                        #ident::#variant_ident(__inner) => {
                            ::core::option::Option::Some(
                                <#user_ty as ::abs_denco::message::TrEncode>::encoder_with_ctx(
                                    __inner,
                                    *config,
                                ),
                            )
                        }
                        _ => ::core::option::Option::None,
                    }
                };
            }
            quote! {
                match self {
                    #ident::#variant_ident(__inner) => {
                        ::core::option::Option::Some(__inner.denco_encoder(config))
                    }
                    _ => ::core::option::Option::None,
                }
            }
        }
        EnumChildContext::Tuple(variant_index, element_index) => {
            let variant = &variants[variant_index];
            let variant_ident = &variant.ident;
            let VariantShape::Tuple(elements) = &variant.shape else {
                return quote! { ::core::option::Option::None };
            };
            let bindings: Vec<TokenStream2> = elements
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    if index == element_index {
                        format_ident!("__inner")
                    } else {
                        format_ident!("_")
                    }
                })
                .map(|ident| quote! { #ident })
                .collect();
            if let Some(adapter) = &child.adapter_ {
                let user_ty = &child.user_ty;
                return quote! {
                    match self {
                        #ident::#variant_ident(#(#bindings),*) => {
                            ::core::option::Option::Some(
                                <#adapter as ::abs_denco::message::TrEncode<#user_ty>>::encoder_with_ctx(
                                    __inner,
                                    *config,
                                ),
                            )
                        }
                        _ => ::core::option::Option::None,
                    }
                };
            }
            if child.delegate {
                let user_ty = &child.user_ty;
                return quote! {
                    match self {
                        #ident::#variant_ident(#(#bindings),*) => {
                            ::core::option::Option::Some(
                                <#user_ty as ::abs_denco::message::TrEncode>::encoder_with_ctx(
                                    __inner,
                                    *config,
                                ),
                            )
                        }
                        _ => ::core::option::Option::None,
                    }
                };
            }
            quote! {
                match self {
                    #ident::#variant_ident(#(#bindings),*) => {
                        ::core::option::Option::Some(__inner.denco_encoder(config))
                    }
                    _ => ::core::option::Option::None,
                }
            }
        }
        EnumChildContext::StructField(variant_index, field_index) => {
            let variant = &variants[variant_index];
            let variant_ident = &variant.ident;
            let VariantShape::Struct(struct_schema) = &variant.shape else {
                return quote! { ::core::option::Option::None };
            };
            let Some(field) = struct_schema
                .fields
                .iter()
                .find(|field| field.index == field_index)
            else {
                return quote! { ::core::option::Option::None };
            };
            let field_ident = &field.ident;
            if let Some(adapter) = &child.adapter_ {
                let user_ty = &child.user_ty;
                return quote! {
                    match self {
                        #ident::#variant_ident { #field_ident: __inner, .. } => {
                            ::core::option::Option::Some(
                                <#adapter as ::abs_denco::message::TrEncode<#user_ty>>::encoder_with_ctx(
                                    __inner,
                                    *config,
                                ),
                            )
                        }
                        _ => ::core::option::Option::None,
                    }
                };
            }
            if child.delegate {
                let user_ty = &child.user_ty;
                return quote! {
                    match self {
                        #ident::#variant_ident { #field_ident: __inner, .. } => {
                            ::core::option::Option::Some(
                                <#user_ty as ::abs_denco::message::TrEncode>::encoder_with_ctx(
                                    __inner,
                                    *config,
                                ),
                            )
                        }
                        _ => ::core::option::Option::None,
                    }
                };
            }
            if child.optional {
                quote! {
                    match self {
                        #ident::#variant_ident { #field_ident: __inner, .. } => {
                            __inner
                                .as_ref()
                                .map(|__value| __value.denco_encoder(config))
                        }
                        _ => ::core::option::Option::None,
                    }
                }
            } else {
                quote! {
                    match self {
                        #ident::#variant_ident { #field_ident: __inner, .. } => {
                            ::core::option::Option::Some(__inner.denco_encoder(config))
                        }
                        _ => ::core::option::Option::None,
                    }
                }
            }
        }
    }
}
