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

/// struct 的嵌套子 generator 槽信息。
struct StructChild {
    field_index: usize,
    field_ident: Ident,
    slot_ident: Ident,
    generic_ident: Ident,
    /// 字段是否为 `Option<用户类型>`（`None` 在 `OptionRepr::Null` 下写 null）。
    optional: bool,
    /// 单值包装容器种类（`Box<T>` / `Rc<T>` / `Arc<T>`）。
    wrapper: Option<crate::schema_::WrapperKind>,
}

/// 收集 struct 的嵌套用户类型字段（Required / Default / `Option<用户类型>`）。
fn struct_children_(fields: &[FieldSchema]) -> Result<Vec<StructChild>> {
    let mut children = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let wrapper = match field.wire {
            WireShape::UserType => None,
            WireShape::WrappedUser { container } => Some(container),
            _ => continue,
        };
        let ordinal = children.len();
        children.push(StructChild {
            field_index: field.index,
            field_ident: field.ident.clone(),
            slot_ident: format_ident!("__child_{}_", ordinal),
            generic_ident: format_ident!("__G{}", ordinal),
            optional: field.presence == Presence::Optional,
            wrapper,
        });
    }
    Ok(children)
}

/// struct 的 `Vec<用户类型>` 字段子 generator 槽信息。
struct StructVecChild {
    field_index: usize,
    field_ident: Ident,
    slot_ident: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    factory_slot: Ident,
    /// 字段类型是 `Option<Vec<Inner>>`。
    field_optional: bool,
    /// 元素类型是 `Option<Inner>`。
    elem_optional: bool,
    /// 序列访问方式：带 allocator 的标准容器 vs 切片/数组/owned 切片。
    access: UserSeqAccess,
    /// 元素用户类型（子 generator 的 `Output` 关联类型）。
    user_ty: Type,
}

/// 用户类型序列字段的编码访问方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UserSeqAccess {
    /// 标准容器（`Vec` / `VecDeque` / `BTreeSet` 等）：按下标或迭代访问。
    Container(crate::schema_::SeqContainerKind),
    /// 切片 / 数组 / owned 切片：一律 `&value[offset]` 访问。
    SliceLike,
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
        if !matches!(field.wire, WireShape::MapUser { .. }) || field.presence == Presence::Skipped {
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
    field_ident: Ident,
    /// 字段类型是 `Option<Vec<map>>`。
    field_optional: bool,
    /// 元素位置是 `Option<map>`。
    elem_optional: bool,
    /// 外层容器种类。
    container: crate::schema_::SeqContainerKind,
    /// 元素 map 的 key kind。
    key: LeafKind,
    /// 元素 map 的 value 形态。
    value: crate::schema_::MapElemValue,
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
        let WireShape::VecMap {
            container,
            elem_optional,
            value,
            ..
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
            crate::schema_::MapElemValue::User => Some(StructVecMapUser {
                slot_ident: format_ident!("__child_vec_map_{}_", ordinal),
                generic_ident: format_ident!("__CVM{}", ordinal),
                factory_generic_ident: format_ident!("__CVMF{}", ordinal),
                factory_slot: format_ident!("__child_vec_map_factory_{}_", ordinal),
                user_ty: crate::schema_::map_value_ty_(&elem_map_ty),
            }),
            crate::schema_::MapElemValue::Leaf(_) => None,
        };
        children.push(StructVecMapChild {
            field_index: field.index,
            field_ident: field.ident.clone(),
            field_optional: field.presence == Presence::Optional,
            elem_optional,
            container,
            key: match field.wire {
                WireShape::VecMap { key, .. } => key,
                _ => continue,
            },
            value,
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
    field_ident: Ident,
    /// 字段类型是 `Option<Vec<Vec<T>>>`。
    field_optional: bool,
    /// 外层元素类型是 `Option<内层序列>`（写入显式 null）。
    elem_optional: bool,
    /// 外层容器种类。
    container: crate::schema_::SeqContainerKind,
    /// 内层容器种类（`Vec` / `VecDeque` / `LinkedList` / 集合等）。
    inner_container: crate::schema_::SeqContainerKind,
    /// 内层元素是否 `Option<...>`（写入显式 null）。
    inner_elem_optional: bool,
    /// 内层元素形态。
    inner: crate::schema_::NestedInnerElem,
    /// 内层用户类型元素的子 generator（leaf 内层为 `None`）。
    user: Option<StructNestedUser>,
}

/// 收集 struct 的嵌套内联序列字段。
fn struct_nested_children_(fields: &[FieldSchema]) -> Vec<StructNestedChild> {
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
        let user = nested_user_slot_(
            field,
            inner,
            crate::schema_::nested_seq_inner_elem_ty_(&field.ty),
            ordinal,
            "__GN",
            "__GNF",
        );
        out.push(StructNestedChild {
            field_index: field.index,
            field_ident: field.ident.clone(),
            field_optional: field.presence == Presence::Optional,
            elem_optional,
            container,
            inner_container,
            inner_elem_optional,
            inner,
            user,
        });
    }
    out
}

/// struct 的 map 内联序列字段（`BTreeMap<K, Vec<T>>` 等，内层容器与内层元素
/// `Option` 均已参数化）generator 信息。
struct StructMapNestedChild {
    field_index: usize,
    field_ident: Ident,
    /// 字段类型是 `Option<map>`（`None` 在 `OptionRepr::Null` 下写 null）。
    field_optional: bool,
    /// key 的叶子 kind。
    key: LeafKind,
    /// 内层容器种类（`Vec` / `VecDeque` / `LinkedList` / 集合等）。
    inner_container: crate::schema_::SeqContainerKind,
    /// 内层元素是否 `Option<...>`（写入显式 null）。
    inner_elem_optional: bool,
    /// 内层元素形态。
    inner: crate::schema_::NestedInnerElem,
    /// 内层用户类型元素的子 generator。
    user: Option<StructNestedUser>,
}

/// 收集 struct 的 map 内联序列字段。
fn struct_map_nested_children_(fields: &[FieldSchema]) -> Vec<StructMapNestedChild> {
    let mut out = Vec::new();
    for field in fields {
        let WireShape::MapNestedSeq {
            container: _,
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
        let user = nested_user_slot_(
            field,
            inner,
            crate::schema_::map_nested_inner_elem_ty_(&field.ty),
            ordinal,
            "__GMN",
            "__GMNF",
        );
        out.push(StructMapNestedChild {
            field_index: field.index,
            field_ident: field.ident.clone(),
            field_optional: field.presence == Presence::Optional,
            key,
            inner_container,
            inner_elem_optional,
            inner,
            user,
        });
    }
    out
}

/// 内层用户类型元素的子 generator 槽（leaf 内层返回 `None`）。
fn nested_user_slot_(
    field: &FieldSchema,
    inner: crate::schema_::NestedInnerElem,
    user_ty: Type,
    ordinal: usize,
    generic_prefix: &str,
    factory_generic_prefix: &str,
) -> Option<StructNestedUser> {
    let crate::schema_::NestedInnerElem::User = inner else {
        return None;
    };
    Some(StructNestedUser {
        slot_ident: format_ident!("__child_nested_{}_", field.index),
        generic_ident: format_ident!("{}{}", generic_prefix, ordinal),
        factory_generic_ident: format_ident!("{}{}", factory_generic_prefix, ordinal),
        factory_slot: format_ident!("__child_nested_factory_{}_", field.index),
        user_ty,
    })
}

/// 收集 struct 的 `Vec<用户类型>` / `Vec<Option<用户类型>>` 字段。
fn struct_vec_children_(fields: &[FieldSchema]) -> Vec<StructVecChild> {
    let mut children = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let (access, elem_optional) = match field.wire {
            WireShape::VecUser {
                container,
                elem_optional,
            } => (UserSeqAccess::Container(container), elem_optional),
            WireShape::ArrayUser { .. }
            | WireShape::OwnedSliceUser { .. }
            | WireShape::SliceUser { .. } => (UserSeqAccess::SliceLike, false),
            _ => continue,
        };
        let ordinal = children.len();
        children.push(StructVecChild {
            field_index: field.index,
            field_ident: field.ident.clone(),
            slot_ident: format_ident!("__child_vec_{}_", ordinal),
            generic_ident: format_ident!("__GV{}", ordinal),
            factory_generic_ident: format_ident!("__GVF{}", ordinal),
            factory_slot: format_ident!("__child_vec_factory_{}_", ordinal),
            field_optional: field.presence == Presence::Optional,
            elem_optional,
            access,
            user_ty: crate::schema_::seq_user_elem_ty_(&field.ty),
        });
    }
    children
}

/// CP2 batch 1：`Vec<leaf>` / `Vec<Option<leaf>>` 字段的编码容器子机接线信息。
///
/// 仅在 `wire_::GEN_FLAGS.leaf_seq_` 打开时收集；关闭时为空，字段仍走 S1 的扁平
/// `FieldBegin` / `SeqElem` arm（旧路径可回退）。
struct SeqMachineEnc {
    /// 字段下标。
    field_index_: usize,
    /// 字段标识符（可选字段 `None` 分支取 `__value.field.as_ref()`）。
    field_ident_: Ident,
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
        if field.presence == Presence::Skipped {
            continue;
        }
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
        // 字段位置 `Option<Box<T>>`（内部是 leaf 形态）暂继续走旧扁平路径：
        // `or_null()` 不覆盖 `NeedValue`，null 由父机的 `Value{Null}` 分支处理。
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
        let is_wrapped_user = is_wrapped && matches!(field.wire, WireShape::WrappedUser { .. });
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
            || (is_array && matches!(field.wire, WireShape::ArrayUser { .. }))
            || (is_owned && matches!(field.wire, WireShape::OwnedSliceUser { .. }))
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
            match field.wire {
                WireShape::MapUser { .. } => {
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
                _ => (None, None),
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
        if is_leaf || is_borrowed_leaf {
            match field.wire {
                WireShape::VecLeaf {
                    kind: field_kind, ..
                } => kind = field_kind,
                WireShape::BorrowedSliceLeaf {
                    kind: field_kind, ..
                } => kind = field_kind,
                _ => {}
            }
        } else if is_owned
            && !matches!(field.wire, WireShape::OwnedSliceUser { .. })
            && let WireShape::OwnedSlice {
                kind: field_kind, ..
            } = field.wire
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
        let field_ident = &field.ident;
        // 数据引用表达式：数组借出 `&[E]`、owned 切片 / 单值包装解引用到内部
        // 值；`WrappedUser` 的转发 generator 不需要数据（`()`）。
        let mut data_expr = quote! { (&__value.#field_ident) };
        let mut data_expr_optional = quote! { __vec };
        if is_wrapped_user {
            data_expr = quote! { () };
            data_expr_optional = quote! { () };
        } else if is_array {
            data_expr = quote! { (&__value.#field_ident[..]) };
            data_expr_optional = quote! { (&__vec[..]) };
        } else if is_owned || is_wrapped {
            // `Box<[T]>` / `Rc<[T]>` / `Arc<[T]>` / `Box<T>` / `Rc<T>` / `Arc<T>`：
            // 一次解引用得到容器内部值，再借出（`&*field` 而非 `&**field`：后者
            // 对 `Rc<[T]>` / `Arc<String>` 会继续解引用到 unsized / `str`）。
            data_expr = quote! { (&*__value.#field_ident) };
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
            field_ident_: field.ident.clone(),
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
            let field_ident = &machine.field_ident_;
            let ctor = &machine.ctor_;
            let ctor_optional = &machine.ctor_optional_;
            let kind_tokens = &machine.kind_tokens_;
            if machine.field_optional_ {
                quote! {
                    #field_index => {
                        match __value.#field_ident.as_ref() {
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
                                    value: ::abs_denco::message::ValueRef::Null,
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
    let array_children: Vec<(usize, Ident, usize, LeafKind, bool)> = fields
        .iter()
        .filter_map(|field| match field.wire {
            WireShape::ArrayLeaf { kind, len } => Some((
                field.index,
                field.ident.clone(),
                len,
                kind,
                field.presence == Presence::Optional,
            )),
            // P3-5b：数组元素是借用 leaf（`[&'a str; N]` 等），payload 直接从
            // 借用引用取（`leaf_payload_from_ref_` 对 `&&str` 经 blanket AsRef 可用）。
            WireShape::ArrayBorrowedLeaf { elem, len } => Some((
                field.index,
                field.ident.clone(),
                len,
                elem.leaf_kind_(),
                field.presence == Presence::Optional,
            )),
            _ => None,
        })
        .collect();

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
            let field_ident = &child.field_ident;
            if child.optional {
                quote! {
                    self.#field_ident
                        .as_ref()
                        .map(|__inner| __inner.denco_encoder(config))
                }
            } else if child.wrapper.is_some() {
                quote! { (&*self.#field_ident).denco_encoder(config) }
            } else {
                quote! { self.#field_ident.denco_encoder(config) }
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
    let vec_map_elem_arms = build_vec_map_elem_arms_(&vec_map_children, &state_ident);
    let vec_map_entry_arms = build_vec_map_entry_arms_(&vec_map_children, &state_ident);
    let vec_map_child_arms = build_vec_map_child_arms_(&vec_map_children, &state_ident);
    let vec_map_child_ack_arms = build_vec_map_child_ack_arms_(&vec_map_children);

    let map_begin_arms = build_map_begin_arms_encode_(fields, &state_ident);
    let map_seq_arms = build_map_seq_arms_encode_(fields, &state_ident);
    let map_entry_arms = build_map_entry_arms_encode_(fields, &map_children, &state_ident);
    let map_entry_child_arms =
        build_map_entry_child_arms_encode_(fields, &map_children, &state_ident);
    let map_entry_next_arms = build_map_entry_next_arms_encode_(fields, &state_ident);
    let map_end_arms = build_map_end_arms_encode_(fields, &state_ident);
    let map_begin_ack_arms = build_map_begin_ack_arms_encode_(fields, &state_ident);
    let map_child_ack_arms = build_map_child_ack_arms_encode_(&map_children);
    let vec_begin_arms = build_vec_begin_arms_(&vec_children, &state_ident);
    let vec_seq_arms = build_vec_seq_arms_(&vec_children, &state_ident);
    let vec_start_arms = build_vec_start_arms_(&vec_children, &state_ident);
    let vec_child_arms = build_vec_child_arms_(&vec_children, &state_ident);
    let vec_next_arms = build_vec_next_arms_(&vec_children, &state_ident);
    let vec_begin_ack_arms = build_vec_begin_ack_arms_(&vec_children, &state_ident);
    let array_begin_arms = build_array_begin_arms_encode_(&array_children, &state_ident);
    let array_seq_arms = build_array_seq_arms_encode_(&array_children, &state_ident);
    let array_start_arms = build_array_start_arms_encode_(&array_children, &state_ident);
    let array_next_arms = build_array_next_arms_encode_(&array_children, &state_ident);
    let nested_outer_start_arms = build_nested_outer_start_arms_(&nested_children, &state_ident);
    let nested_inner_elem_arms = build_nested_inner_elem_arms_(&nested_children, &state_ident);
    let nested_inner_child_arms = build_nested_inner_child_arms_(&nested_children, &state_ident);
    let nested_inner_child_ack_arms = build_nested_inner_child_ack_arms_(&nested_children);
    let map_nested_entry_arms = build_map_nested_entry_arms_(&map_nested_children, &state_ident);
    let map_nested_value_arms = build_map_nested_value_arms_(&map_nested_children, &state_ident);
    let map_nested_elem_arms = build_map_nested_elem_arms_(&map_nested_children, &state_ident);
    let map_nested_child_arms = build_map_nested_child_arms_(&map_nested_children, &state_ident);
    let map_nested_child_ack_arms = build_map_nested_child_ack_arms_(&map_nested_children);
    let map_nested_after_inner_arms =
        build_map_nested_after_inner_arms_(&map_nested_children, &state_ident);
    let array_begin_ack_arms = build_array_begin_ack_arms_encode_(&array_children, &state_ident);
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
    let vec_child_ack_arms = build_vec_child_ack_arms_(&vec_children);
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
            VecBegin(usize),
            VecSeq(usize),
            VecStart(usize, usize),
            VecChild(usize, usize),
            VecNext(usize, usize),
            VecMapElem(usize, usize),
            VecMapEntry(usize, usize, usize),
            VecMapChild(usize, usize, usize),
            MapBegin(usize),
            MapSeq(usize),
            MapEntry(usize, usize),
            MapEntryChild(usize, usize),
            MapEntryNext(usize, usize),
            MapEnd(usize),
            NestedOuterStart(usize, usize),
            NestedInnerElem(usize, usize, usize),
            NestedInnerChild(usize, usize, usize),
            MapNestedEntry(usize, usize),
            MapNestedValue(usize, usize),
            MapNestedElem(usize, usize, usize),
            MapNestedChild(usize, usize, usize),
            MapNestedAfterInner(usize, usize),
            ArrayBegin(usize),
            ArraySeq(usize),
            ArrayStart(usize, usize),
            ArrayNext(usize, usize),
            Done,
        }

        #[allow(non_camel_case_types)]
        struct #encoder_ident<'v, #(#encode_generic_params),*> {
            value_: &'v #value_ty,
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            count_: usize,
            #(#all_child_slot_decls)*
            #(#seq_machine_slot_decls)*
        }

        impl<'v, #(#encode_generic_params),*> #encoder_ident<'v, #(#encode_generic_args),*> {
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
        {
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
                        #state_ident::VecBegin(__index) => match __index {
                            #(#vec_begin_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::VecSeq(__index) => match __index {
                            #(#vec_seq_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::VecStart(__index, __offset) => match __index {
                            #(#vec_start_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::VecChild(__index, __offset) => match __index {
                            #(#vec_child_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::VecNext(__index, __next) => match __index {
                            #(#vec_next_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::VecMapElem(__index, __offset) => match __index {
                            #(#vec_map_elem_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::VecMapEntry(__index, __offset, __entry) => {
                            match __index {
                                #(#vec_map_entry_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::VecMapChild(__index, __offset, __entry) => {
                            match __index {
                                #(#vec_map_child_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::MapBegin(__index) => match __index {
                            #(#map_begin_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::MapSeq(__index) => match __index {
                            #(#map_seq_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::MapEntry(__index, __entry) => match __index {
                            #(#map_entry_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::MapEntryChild(__index, __entry) => match __index {
                            #(#map_entry_child_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::MapEntryNext(__index, __next) => match __index {
                            #(#map_entry_next_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::MapEnd(__index) => match __index {
                            #(#map_end_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::NestedOuterStart(__index, __offset) => match __index {
                            #(#nested_outer_start_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::NestedInnerElem(__index, __offset, __inner_offset) => {
                            match __index {
                                #(#nested_inner_elem_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::NestedInnerChild(__index, __offset, __inner_offset) => {
                            match __index {
                                #(#nested_inner_child_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::MapNestedEntry(__index, __entry) => match __index {
                            #(#map_nested_entry_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::MapNestedValue(__index, __entry) => match __index {
                            #(#map_nested_value_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::MapNestedElem(__index, __entry, __inner_offset) => {
                            match __index {
                                #(#map_nested_elem_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::MapNestedChild(__index, __entry, __inner_offset) => {
                            match __index {
                                #(#map_nested_child_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::MapNestedAfterInner(__index, __entry) => match __index {
                            #(#map_nested_after_inner_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::ArrayBegin(__index) => match __index {
                            #(#array_begin_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::ArraySeq(__index) => match __index {
                            #(#array_seq_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::ArrayStart(__index, __offset) => match __index {
                            #(#array_start_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::ArrayNext(__index, __offset) => match __index {
                            #(#array_next_arms)*
                            _ => return EncodeAction::Done,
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
                    #state_ident::VecBegin(__index) => match __index {
                        #(#vec_begin_ack_arms)*
                        _ => {}
                    },
                    #state_ident::VecChild(__index, _) => match __index {
                        #(#vec_child_ack_arms)*
                        _ => {}
                    },
                    #state_ident::VecMapChild(__index, _, _) => match __index {
                        #(#vec_map_child_ack_arms)*
                        _ => {}
                    },
                    #state_ident::ArrayBegin(__index) => match __index {
                        #(#array_begin_ack_arms)*
                        _ => {}
                    },
                    #state_ident::MapBegin(__index) => match __index {
                        #(#map_begin_ack_arms)*
                        _ => {}
                    },
                    #state_ident::MapEntryChild(__index, _) => match __index {
                        #(#map_child_ack_arms)*
                        _ => {}
                    },
                    #state_ident::NestedInnerChild(__index, _, _) => match __index {
                        #(#nested_inner_child_ack_arms)*
                        _ => {}
                    },
                    #state_ident::MapNestedChild(__index, _, _) => match __index {
                        #(#map_nested_child_ack_arms)*
                        _ => {}
                    },
                    _ => {}
                }
            }
        }

        impl<#(#user_encode_params),*> #value_ty {
            /// 构造借用 `self` 的格式无关编码 generator。
            ///
            /// `config` 为复合层消息策略（`Option` 表示决定 `None` 字段是否
            /// 省略；编码侧由 generator 执行）。
            #[automatically_derived]
            pub fn #encoder_name<'v>(
                &'v self,
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageEncoder<'v> + use<#use_tokens> {
                #encoder_ident::new_(self, *config, #(#all_child_ctor_args),*)
            }
        }
    })
}

/// 生成 `Fields` 状态命中字段后的动作（leaf 直接 `WriteField`，序列先
/// `WriteFieldBegin`）。
fn build_encode_field_arm_(
    field: &FieldSchema,
    state_ident: Ident,
    seq_machines: &[SeqMachineEnc],
) -> TokenStream2 {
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
    // S2 encode 分发统一入口：只要该字段已收集编码容器子机（批次 1/2/3/4 的
    // `VecLeaf` / `VecUser` / 借用切片 / 嵌套内联序列 / map 内联序列），就先
    // `WriteFieldBegin` 再交给 `MachineBegin` 构造子 generator，**不走**旧扁平
    // 状态。旧路径仅在对应 flag 关闭（`seq_machines` 无该字段）时保留。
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
        WireShape::BorrowedStr => {
            let value_expr = leaf_field_value_expr_(field, LeafKind::String);
            quote! {
                #index => {
                    self.state_ = #state_ident::Fields(#index + 1usize);
                    EncodeAction::WriteField {
                        field: #field_ref,
                        key_width: __tag_width,
                        kind: ::abs_denco::message::TokenKind::String,
                        value: #value_expr,
                    }
                }
            }
        }
        WireShape::VecLeaf { .. } => {
            let _ = field_ident;
            // 旧扁平路径（机器字段在函数开头已提前分流到 `MachineBegin`）。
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
        WireShape::VecBorrowedLeaf { .. } => {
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
        WireShape::VecUser { .. }
        | WireShape::ArrayUser { .. }
        | WireShape::OwnedSliceUser { .. } => {
            quote! {
                #index => {
                    self.state_ = #state_ident::VecBegin(#index);
                    EncodeAction::WriteFieldBegin {
                        field: #field_ref,
                        key_width: __tag_width,
                    }
                }
            }
        }
        WireShape::SliceUser { .. } => {
            // 旧扁平路径（机器字段在函数开头已提前分流到 `MachineBegin`）。
            quote! {
                #index => {
                    self.state_ = #state_ident::VecBegin(#index);
                    EncodeAction::WriteFieldBegin {
                        field: #field_ref,
                        key_width: __tag_width,
                    }
                }
            }
        }
        WireShape::ArrayLeaf { .. } | WireShape::ArrayBorrowedLeaf { .. } => {
            if field.presence == Presence::Optional {
                let field_ident = &field.ident;
                quote! {
                    #index => {
                        match __value.#field_ident.as_ref() {
                            ::core::option::Option::Some(_) => {
                                self.state_ = #state_ident::ArrayBegin(#index);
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
                                    value: ::abs_denco::message::ValueRef::Null,
                                }
                            }
                        }
                    }
                }
            } else {
                quote! {
                    #index => {
                        self.state_ = #state_ident::ArrayBegin(#index);
                        EncodeAction::WriteFieldBegin {
                            field: #field_ref,
                            key_width: __tag_width,
                        }
                    }
                }
            }
        }
        WireShape::BorrowedSliceLeaf { .. } => {
            // 旧扁平路径（机器字段在函数开头已提前分流到 `MachineBegin`）。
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
        WireShape::BorrowedBytes { .. } => {
            let field_ident = &field.ident;
            let payload = if field.presence == Presence::Optional {
                quote! {
                    match __value.#field_ident.as_ref() {
                        ::core::option::Option::Some(__inner) => {
                            ::abs_denco::message::ValueRef::Bytes(&**__inner)
                        }
                        ::core::option::Option::None => {
                            ::abs_denco::message::ValueRef::Null
                        }
                    }
                }
            } else {
                quote! {
                    ::abs_denco::message::ValueRef::Bytes(&*__value.#field_ident)
                }
            };
            quote! {
                #index => {
                    self.state_ = #state_ident::Fields(#index + 1usize);
                    EncodeAction::WriteField {
                        field: #field_ref,
                        key_width: __tag_width,
                        kind: ::abs_denco::message::TokenKind::Bytes,
                        value: #payload,
                    }
                }
            }
        }
        WireShape::OwnedSlice { kind, .. } => {
            let field_ident = &field.ident;
            if kind == LeafKind::Bytes {
                let payload = if field.presence == Presence::Optional {
                    quote! {
                        match __value.#field_ident.as_ref() {
                            ::core::option::Option::Some(__inner) => {
                                ::abs_denco::message::ValueRef::Bytes(&**__inner)
                            }
                            ::core::option::Option::None => {
                                ::abs_denco::message::ValueRef::Null
                            }
                        }
                    }
                } else {
                    quote! {
                        ::abs_denco::message::ValueRef::Bytes(&*__value.#field_ident)
                    }
                };
                quote! {
                    #index => {
                        self.state_ = #state_ident::Fields(#index + 1usize);
                        EncodeAction::WriteField {
                            field: #field_ref,
                            key_width: __tag_width,
                            kind: ::abs_denco::message::TokenKind::Bytes,
                            value: #payload,
                        }
                    }
                }
            } else {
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
        }
        WireShape::MapLeaf { .. } | WireShape::MapUser { .. } | WireShape::MapNestedSeq { .. } => {
            quote! {
                #index => {
                    self.state_ = #state_ident::MapBegin(#index);
                    EncodeAction::WriteFieldBegin {
                        field: #field_ref,
                        key_width: __tag_width,
                    }
                }
            }
        }
        WireShape::NestedSeq { .. } => quote! {
            #index => {
                self.state_ = #state_ident::FieldBegin(#index);
                EncodeAction::WriteFieldBegin {
                    field: #field_ref,
                    key_width: __tag_width,
                }
            }
        },
        WireShape::VecMap { .. } => quote! {
            #index => {
                self.state_ = #state_ident::FieldBegin(#index);
                EncodeAction::WriteFieldBegin {
                    field: #field_ref,
                    key_width: __tag_width,
                }
            }
        },
        WireShape::WrappedLeaf { kind, .. } => {
            let field_ident = &field.ident;
            let value_expr = if kind == LeafKind::Unit {
                quote! { ::abs_denco::message::ValueRef::Null }
            } else if field.presence == Presence::Optional {
                let payload_expr = leaf_payload_from_ref_(kind, quote! { (&**__inner) });
                quote! {
                    match __value.#field_ident.as_ref() {
                        ::core::option::Option::Some(__inner) => #payload_expr,
                        ::core::option::Option::None => {
                            ::abs_denco::message::ValueRef::Null
                        }
                    }
                }
            } else {
                leaf_payload_from_ref_(kind, quote! { (&*__value.#field_ident) })
            };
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
        WireShape::WrappedBorrowedLeaf { container: _, elem } => {
            // P3-5b：包装内部是借用 leaf——payload 直接从借用引用取
            // （`Box<&'a str>` 解引用后即 `&str`）。
            let kind = elem.leaf_kind_();
            let kind_tokens = kind.token_kind();
            let value_expr = if field.presence == Presence::Optional {
                let payload_expr = leaf_payload_from_ref_(kind, quote! { (&**__inner) });
                quote! {
                    match __value.#field_ident.as_ref() {
                        ::core::option::Option::Some(__inner) => #payload_expr,
                        ::core::option::Option::None => {
                            ::abs_denco::message::ValueRef::Null
                        }
                    }
                }
            } else {
                leaf_payload_from_ref_(kind, quote! { (&*__value.#field_ident) })
            };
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
        WireShape::WrappedUser { .. } => {
            if field.presence == Presence::Optional {
                let field_ident = &field.ident;
                quote! {
                    #index => {
                        match __value.#field_ident.as_ref() {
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
                                    value: ::abs_denco::message::ValueRef::Null,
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
            }
        }
        WireShape::UserType => {
            if field.presence == Presence::Optional {
                let field_ident = &field.ident;
                quote! {
                    #index => {
                        match __value.#field_ident.as_ref() {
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
                                    value: ::abs_denco::message::ValueRef::Null,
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
            }
        }
    }
}

/// 字段 wire 形态对应的协议 kind。
fn field_kind_tokens_(field: &FieldSchema) -> TokenStream2 {
    match field.wire {
        WireShape::Leaf(kind) => kind.token_kind(),
        WireShape::BorrowedStr => quote!(::abs_denco::message::TokenKind::String),
        WireShape::VecLeaf { kind, .. } | WireShape::BorrowedSliceLeaf { kind, .. } => {
            kind.token_kind()
        }
        WireShape::BorrowedBytes { .. } => quote!(::abs_denco::message::TokenKind::Bytes),
        WireShape::OwnedSlice { kind, .. } => kind.token_kind(),
        WireShape::ArrayLeaf { kind, .. } => kind.token_kind(),
        WireShape::UserType
        | WireShape::WrappedUser { .. }
        | WireShape::VecUser { .. }
        | WireShape::ArrayUser { .. }
        | WireShape::OwnedSliceUser { .. }
        | WireShape::SliceUser { .. }
        | WireShape::MapLeaf { .. }
        | WireShape::MapUser { .. }
        | WireShape::NestedSeq { .. }
        | WireShape::MapNestedSeq { .. }
        | WireShape::VecMap { .. } => {
            quote!(::abs_denco::message::TokenKind::Unit)
        }
        WireShape::WrappedLeaf { kind, .. } => kind.token_kind(),
        WireShape::VecBorrowedLeaf { elem, .. }
        | WireShape::ArrayBorrowedLeaf { elem, .. }
        | WireShape::WrappedBorrowedLeaf { elem, .. } => elem.leaf_kind_().token_kind(),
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
pub(crate) fn leaf_payload_from_ref_(kind: LeafKind, reference: TokenStream2) -> TokenStream2 {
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
    // `Vec<map>`：`FieldBegin` 状态写外层序列头，进入 `VecMapElem`。
    if let WireShape::VecMap { .. } = field.wire {
        let index = field.index;
        let field_ident = &field.ident;
        let body = if field.presence == Presence::Optional {
            quote! {
                match __value.#field_ident.as_ref() {
                    ::core::option::Option::Some(__vec) => {
                        let __len = __vec.len();
                        self.state_ = #state_ident::VecMapElem(#index, 0usize);
                        EncodeAction::WriteSeqBegin { count: __len }
                    }
                    ::core::option::Option::None => {
                        self.state_ = #state_ident::FieldEnd(#index);
                        EncodeAction::WriteValue {
                            kind: ::abs_denco::message::TokenKind::Unit,
                            value: ::abs_denco::message::ValueRef::Null,
                        }
                    }
                }
            }
        } else {
            quote! {
                let __vec = (&__value.#field_ident);
                let __len = __vec.len();
                self.state_ = #state_ident::VecMapElem(#index, 0usize);
                EncodeAction::WriteSeqBegin { count: __len }
            }
        };
        return Some(quote! {
            #index => { #body }
        });
    }
    // 嵌套内联序列：`FieldBegin` 状态写外层序列头，进入 `NestedOuterStart`。
    if let WireShape::NestedSeq { .. } = field.wire {
        let index = field.index;
        let field_ident = &field.ident;
        let body = if field.presence == Presence::Optional {
            quote! {
                match __value.#field_ident.as_ref() {
                    ::core::option::Option::Some(__outer) => {
                        let __len = __outer.len();
                        self.state_ = #state_ident::NestedOuterStart(#index, 0usize);
                        EncodeAction::WriteSeqBegin { count: __len }
                    }
                    ::core::option::Option::None => {
                        self.state_ = #state_ident::FieldEnd(#index);
                        EncodeAction::WriteValue {
                            kind: ::abs_denco::message::TokenKind::Unit,
                            value: ::abs_denco::message::ValueRef::Null,
                        }
                    }
                }
            }
        } else {
            quote! {
                let __outer = (&__value.#field_ident);
                let __len = __outer.len();
                self.state_ = #state_ident::NestedOuterStart(#index, 0usize);
                EncodeAction::WriteSeqBegin { count: __len }
            }
        };
        return Some(quote! {
            #index => { #body }
        });
    }
    let (container, kind, elem_optional, deref) = match field.wire {
        WireShape::VecLeaf {
            container,
            kind,
            elem_optional,
        } => (Some(container), kind, elem_optional, false),
        // P3-5b：容器元素是借用 leaf（`Vec<&'a str>` / `Vec<&'a [u8]>` 等）。
        WireShape::VecBorrowedLeaf {
            container,
            elem,
            elem_optional,
        } => (Some(container), elem.leaf_kind_(), elem_optional, false),
        WireShape::BorrowedSliceLeaf { kind, .. } => (None, kind, false, false),
        WireShape::OwnedSlice {
            kind: LeafKind::Bytes,
            ..
        } => return None,
        WireShape::OwnedSlice { kind, .. } => (None, kind, false, true),
        _ => return None,
    };
    let _ = container;
    let index = field.index;
    let field_ident = &field.ident;
    let kind_tokens = kind.token_kind();
    let _ = elem_optional;
    let vec_ref = if deref {
        quote! { (&*__value.#field_ident) }
    } else {
        quote! { (&__value.#field_ident) }
    };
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
    let (container, kind, elem_optional, deref) = match field.wire {
        WireShape::VecLeaf {
            container,
            kind,
            elem_optional,
        } => (Some(container), kind, elem_optional, false),
        // P3-5b：容器元素是借用 leaf（`Vec<&'a str>` / `Vec<&'a [u8]>` 等）。
        WireShape::VecBorrowedLeaf {
            container,
            elem,
            elem_optional,
        } => (Some(container), elem.leaf_kind_(), elem_optional, false),
        WireShape::BorrowedSliceLeaf { kind, .. } => (None, kind, false, false),
        WireShape::OwnedSlice {
            kind: LeafKind::Bytes,
            ..
        } => return None,
        WireShape::OwnedSlice { kind, .. } => (None, kind, false, true),
        _ => return None,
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
    } else if deref {
        quote! { (&*__value.#field_ident) }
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
    let elem_ref = match container {
        Some(container) => container.elem_ref_expr_(quote! { __vec }, quote! { __offset }),
        None => quote! { &__vec[__offset] },
    };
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
    if !matches!(
        field.wire,
        WireShape::VecLeaf { .. }
            | WireShape::VecBorrowedLeaf { .. }
            | WireShape::BorrowedSliceLeaf { .. }
            | WireShape::SliceUser { .. }
            | WireShape::VecUser { .. }
            | WireShape::ArrayLeaf { .. }
            | WireShape::ArrayUser { .. }
            | WireShape::ArrayBorrowedLeaf { .. }
            | WireShape::OwnedSlice { .. }
            | WireShape::OwnedSliceUser { .. }
            | WireShape::MapLeaf { .. }
            | WireShape::MapUser { .. }
            | WireShape::VecMap { .. }
            | WireShape::NestedSeq { .. }
            | WireShape::MapNestedSeq { .. }
            // batch 6：单值包装字段（机器路径写 `WriteFieldBegin` + 机器动作，
            // 机器 `Done` 后进入 `FieldEnd` 状态，需要补 `WriteFieldEnd`）。
            | WireShape::WrappedLeaf { .. }
            | WireShape::WrappedUser { .. }
            | WireShape::WrappedBorrowedLeaf { .. }
    ) {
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
                node: &element.node,
                optional: false,
            }),
            VariantShape::Tuple(elements) => {
                for (element_index, element) in elements.iter().enumerate() {
                    sites.push(EnumPayloadSite {
                        context: EnumChildContext::Tuple(variant_index, element_index),
                        ty: &element.ty,
                        wire: &element.wire,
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
                        node: &field.node,
                        optional: field.presence == Presence::Optional,
                    });
                }
            }
        }
    }
    sites
}

/// enum payload 序列容器的编码信息。
///
/// 统一状态机覆盖「用户类型元素」与「tuple 元素位置的 leaf 元素」两类：newtype
/// payload 与 struct variant 字段的 `Vec<leaf>` 仍走既有 `PayloadSeq` /
/// `FieldSeq` 状态，这里不收集；tuple 元素位置的 `Vec<leaf>` 与全部 `Vec<用户
/// 类型>` 走本状态机（与解码侧对称）。
struct EnumVecChild {
    context: EnumChildContext,
    ordinal: usize,
    /// 元素是 leaf 时的 kind（`Vec<用户类型>` 为 `None`）。
    kind: Option<LeafKind>,
    /// 元素是已派生用户类型时的类型（leaf 元素为 `None`）。
    user_ty: Option<Type>,
    slot_ident: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    factory_slot: Ident,
}

/// 收集 enum payload 位置统一序列状态机覆盖的容器。
fn enum_vec_children_(enum_schema: &EnumSchema) -> Vec<EnumVecChild> {
    let mut children: Vec<EnumVecChild> = Vec::new();
    for site in enum_payload_sites_(enum_schema) {
        let (kind, elem_optional) = match site.wire {
            WireShape::VecLeaf {
                container: _,
                kind,
                elem_optional,
            } => {
                // newtype / struct variant 字段的 leaf 序列保留既有路径。
                if !matches!(site.context, EnumChildContext::Tuple(_, _)) {
                    continue;
                }
                (Some(*kind), *elem_optional)
            }
            WireShape::VecUser {
                container: _,
                elem_optional,
            } => (None, *elem_optional),
            // P3-5c/c2b：tuple 元素是借用切片（leaf 元素）。
            WireShape::BorrowedSliceLeaf { kind, .. } => {
                if !matches!(site.context, EnumChildContext::Tuple(_, _)) {
                    continue;
                }
                (Some(*kind), false)
            }
            // P3-5c/c2c：借用切片（用户类型元素 `&'a [Inner]`，所有位置）。
            WireShape::SliceUser { .. } => (None, false),
            _ => continue,
        };
        let ordinal = children.len();
        let user_ty = match site.wire {
            WireShape::VecUser { .. } => Some(crate::schema_::sequence_user_ty_(site.ty)),
            // P3-5c/c2c：借用切片的元素类型是用户类型。
            WireShape::SliceUser { .. } => Some(crate::schema_::borrowed_slice_elem_ty_(site.ty)),
            _ => None,
        };
        let _ = (elem_optional, site.optional);
        children.push(EnumVecChild {
            context: site.context,
            ordinal,
            kind,
            user_ty,
            slot_ident: format_ident!("__child_pvec_{}_", ordinal),
            generic_ident: format_ident!("__PVC{}", ordinal),
            factory_generic_ident: format_ident!("__PVF{}", ordinal),
            factory_slot: format_ident!("__child_pvec_factory_{}_", ordinal),
        });
    }
    children
}

/// enum payload 自由 map 容器的编码信息。
struct EnumMapChild {
    context: EnumChildContext,
    ordinal: usize,
    key: LeafKind,
    /// `MapLeaf` 的 value kind（`MapUser` 为 `None`）。
    value: Option<LeafKind>,
    /// `MapUser` 的 value 用户类型（`MapLeaf` 为 `None`）。
    user_ty: Option<Type>,
    slot_ident: Ident,
    generic_ident: Ident,
    factory_generic_ident: Ident,
    factory_slot: Ident,
}

/// 收集 enum payload 位置的自由 map 容器。
fn enum_map_children_(enum_schema: &EnumSchema) -> Vec<EnumMapChild> {
    let mut children: Vec<EnumMapChild> = Vec::new();
    for site in enum_payload_sites_(enum_schema) {
        let (key, value, user_ty) = match site.wire {
            WireShape::MapLeaf { key, value, .. } => (*key, Some(*value), None),
            WireShape::MapUser { key, .. } => {
                (*key, None, Some(crate::schema_::map_value_ty_(site.ty)))
            }
            _ => continue,
        };
        let ordinal = children.len();
        children.push(EnumMapChild {
            context: site.context,
            ordinal,
            key,
            value,
            user_ty,
            slot_ident: format_ident!("__child_pmap_{}_", ordinal),
            generic_ident: format_ident!("__PMC{}", ordinal),
            factory_generic_ident: format_ident!("__PMF{}", ordinal),
            factory_slot: format_ident!("__child_pmap_factory_{}_", ordinal),
        });
    }
    children
}

/// 按 context 查序列容器子机的扁平序号。
fn enum_vec_ordinal_(vec_children: &[EnumVecChild], context: EnumChildContext) -> Option<usize> {
    vec_children
        .iter()
        .find(|child| child.context == context)
        .map(|child| child.ordinal)
}

/// 按 context 查 map 容器子机的扁平序号。
fn enum_map_ordinal_(map_children: &[EnumMapChild], context: EnumChildContext) -> Option<usize> {
    map_children
        .iter()
        .find(|child| child.context == context)
        .map(|child| child.ordinal)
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
    /// payload 的扁平 wire 形态（决定数据引用表达式）。
    wire_: WireShape,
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
            // 字段位置 `Option<Box<T>>`（内部 leaf 形态）在编码侧同 struct 字段：
            // 继续走旧扁平路径（`None` 的 null 语义与旧路径一致）。
            !(site.optional
                && matches!(
                    site.wire,
                    WireShape::WrappedLeaf { .. } | WireShape::WrappedBorrowedLeaf { .. }
                ))
        }
        _ => false,
    }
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
        let pair: Option<(Ident, Ident)> = match site.wire {
            WireShape::WrappedUser { .. } => {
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
            WireShape::VecUser { .. }
            | WireShape::SliceUser { .. }
            | WireShape::ArrayUser { .. }
            | WireShape::OwnedSliceUser { .. }
            | WireShape::MapUser { .. } => {
                let user_ty = match site.wire {
                    WireShape::MapUser { .. } => crate::schema_::map_value_ty_(site.ty),
                    _ => crate::schema_::seq_user_elem_ty_(site.ty),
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
            _ => None,
        };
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
            wire_: *site.wire,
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
fn enum_payload_machine_data_expr_(wire: WireShape, binding: &TokenStream2) -> TokenStream2 {
    match wire {
        // 单值包装在 wire 上就是内部值本身：`Box<T>` / `Box<[T]>` 一次解引用。
        WireShape::WrappedUser { .. } => quote! { () },
        WireShape::WrappedLeaf { .. } | WireShape::WrappedBorrowedLeaf { .. } => {
            quote! { (&**#binding) }
        }
        WireShape::OwnedSlice { .. } | WireShape::OwnedSliceUser { .. } => {
            quote! { (&**#binding) }
        }
        // 定长数组的 generator 数据源是 `&'v [E]`。
        WireShape::ArrayLeaf { .. }
        | WireShape::ArrayUser { .. }
        | WireShape::ArrayBorrowedLeaf { .. } => quote! { (&(#binding)[..]) },
        _ => quote! { #binding },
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
    let data_expr = enum_payload_machine_data_expr_(machine.wire_, binding);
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

/// enum payload 序列容器（用户类型元素）的编码臂数据（按扁平序号索引）。
struct EnumVecEncodeArm {
    /// 每个臂开头重建的 variant 绑定语句。
    bindings: TokenStream2,
    /// 访问容器引用的表达式（类型为 `&Vec<...>` / `&VecDeque<...>` 等）。
    access: TokenStream2,
    /// 元素引用表达式。
    elem_ref: TokenStream2,
    /// 元素类型是 `Option<...>`（元素位置写显式 null）。
    elem_optional: bool,
    /// 内层序列结束后的收尾代码（含 `return`）。
    after: TokenStream2,
}

/// enum payload 自由 map 容器的编码臂数据（按扁平序号索引）。
struct EnumMapEncodeArm {
    bindings: TokenStream2,
    /// 访问 map 引用的表达式（类型为 `&Map<...>`）。
    access: TokenStream2,
    /// 内层 map 结束后的收尾代码（含 `return`）。
    after: TokenStream2,
}

/// 收集 enum 各 variant 里的嵌套用户类型 payload（含 `Box<T>` 等单值包装容器）。
fn enum_children_(enum_schema: &EnumSchema, enum_payload: bool) -> Result<Vec<EnumChild>> {
    let mut children: Vec<EnumChild> = Vec::new();
    for site in enum_payload_sites_(enum_schema) {
        match site.wire {
            WireShape::UserType | WireShape::WrappedUser { .. } => {}
            // batch 7：用户元素数组 / owned 切片改由容器子 generator 接管。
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
        }
        let ordinal = children.len();
        children.push(EnumChild {
            context: site.context,
            slot_ident: format_ident!("__child_{}_", ordinal),
            generic_ident: format_ident!("__G{}", ordinal),
            optional: site.optional,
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
    let variants = &enum_schema.variants;
    let children = enum_children_(enum_schema, crate::wire_::GEN_FLAGS.enum_payload_)?;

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
    // batch 7：`enum_payload_` 打开时 payload 容器全部由容器子 generator 接管，
    // 旧的 payload 序列 / map 专用状态机不再收集（关闭分支保留，可整批回退）。
    let (vec_children, map_children) = if crate::wire_::GEN_FLAGS.enum_payload_ {
        (Vec::new(), Vec::new())
    } else {
        (
            enum_vec_children_(enum_schema),
            enum_map_children_(enum_schema),
        )
    };
    let payload_machines = if crate::wire_::GEN_FLAGS.enum_payload_ {
        enum_payload_machines_encode_(enum_schema, &children, schema)?
    } else {
        Vec::new()
    };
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
    let vec_generic_params: Vec<TokenStream2> = vec_children
        .iter()
        .filter_map(|child| child.user_ty.as_ref().map(|_| child))
        .map(|child| {
            let generic = &child.generic_ident;
            quote! { #generic: ::abs_denco::message::TrMessageEncoder<'v> }
        })
        .collect();
    let vec_factory_generic_params: Vec<TokenStream2> = vec_children
        .iter()
        .filter_map(|child| child.user_ty.as_ref().map(|user_ty| (child, user_ty)))
        .map(|(child, user_ty)| {
            let factory_generic = &child.factory_generic_ident;
            let generic = &child.generic_ident;
            quote! {
                #factory_generic: ::core::ops::Fn(
                    &'v #user_ty,
                    &::abs_denco::message::MessageConfig,
                ) -> #generic
                    + ::core::marker::Copy
            }
        })
        .collect();
    let vec_child_slot_decls: Vec<TokenStream2> = vec_children
        .iter()
        .filter(|child| child.user_ty.is_some())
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
        .filter(|child| child.user_ty.is_some())
        .map(|child| {
            let factory_slot = &child.factory_slot;
            let factory_generic = &child.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let vec_child_inits: Vec<TokenStream2> = vec_children
        .iter()
        .filter(|child| child.user_ty.is_some())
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
        .filter_map(|child| child.user_ty.as_ref())
        .map(|user_ty| {
            quote! {
                |__elem: &'v #user_ty, __config: &::abs_denco::message::MessageConfig| {
                    __elem.denco_encoder(__config)
                }
            }
        })
        .collect();
    let map_generic_params: Vec<TokenStream2> = map_children
        .iter()
        .filter(|child| child.user_ty.is_some())
        .map(|child| {
            let generic = &child.generic_ident;
            quote! { #generic: ::abs_denco::message::TrMessageEncoder<'v> }
        })
        .collect();
    let map_factory_generic_params: Vec<TokenStream2> = map_children
        .iter()
        .filter_map(|child| child.user_ty.as_ref().map(|user_ty| (child, user_ty)))
        .map(|(child, user_ty)| {
            let factory_generic = &child.factory_generic_ident;
            let generic = &child.generic_ident;
            quote! {
                #factory_generic: ::core::ops::Fn(
                    &'v #user_ty,
                    &::abs_denco::message::MessageConfig,
                ) -> #generic
                    + ::core::marker::Copy
            }
        })
        .collect();
    let map_child_slot_decls: Vec<TokenStream2> = map_children
        .iter()
        .filter(|child| child.user_ty.is_some())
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
        .filter(|child| child.user_ty.is_some())
        .map(|child| {
            let factory_slot = &child.factory_slot;
            let factory_generic = &child.factory_generic_ident;
            quote! { #factory_slot: #factory_generic }
        })
        .collect();
    let map_child_inits: Vec<TokenStream2> = map_children
        .iter()
        .filter(|child| child.user_ty.is_some())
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
        .filter_map(|child| child.user_ty.as_ref())
        .map(|user_ty| {
            quote! {
                |__elem: &'v #user_ty, __config: &::abs_denco::message::MessageConfig| {
                    __elem.denco_encoder(__config)
                }
            }
        })
        .collect();
    let all_generic_params: Vec<TokenStream2> = generic_params
        .iter()
        .cloned()
        .chain(vec_generic_params.iter().cloned())
        .chain(vec_factory_generic_params.iter().cloned())
        .chain(map_generic_params.iter().cloned())
        .chain(map_factory_generic_params.iter().cloned())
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
            .filter(|child| child.user_ty.is_some())
            .map(|child| child.generic_ident.clone()),
    );
    all_generic_idents.extend(
        vec_children
            .iter()
            .filter(|child| child.user_ty.is_some())
            .map(|child| child.factory_generic_ident.clone()),
    );
    all_generic_idents.extend(
        map_children
            .iter()
            .filter(|child| child.user_ty.is_some())
            .map(|child| child.generic_ident.clone()),
    );
    all_generic_idents.extend(
        map_children
            .iter()
            .filter(|child| child.user_ty.is_some())
            .map(|child| child.factory_generic_ident.clone()),
    );
    all_generic_idents.extend(payload_machine_generic_idents.iter().cloned());
    let all_child_slot_decls: Vec<TokenStream2> = child_slot_decls
        .iter()
        .cloned()
        .chain(vec_child_slot_decls.iter().cloned())
        .chain(map_child_slot_decls.iter().cloned())
        .chain(payload_machine_slot_decls.iter().cloned())
        .chain(payload_machine_factory_decls.iter().cloned())
        .collect();
    let all_child_params: Vec<TokenStream2> = child_params
        .iter()
        .cloned()
        .chain(vec_child_params.iter().cloned())
        .chain(map_child_params.iter().cloned())
        .chain(payload_machine_factory_params.iter().cloned())
        .collect();
    let all_child_inits: Vec<TokenStream2> = child_inits
        .iter()
        .cloned()
        .chain(vec_child_inits.iter().cloned())
        .chain(map_child_inits.iter().cloned())
        .chain(payload_machine_slot_inits.iter().cloned())
        .chain(payload_machine_factory_inits.iter().cloned())
        .collect();
    let all_child_ctor_args: Vec<TokenStream2> = child_ctor_args
        .iter()
        .cloned()
        .chain(vec_child_ctor_args.iter().cloned())
        .chain(map_child_ctor_args.iter().cloned())
        .chain(payload_machine_new_param_args.iter().cloned())
        .collect();
    let mut vec_arm_data: Vec<Option<EnumVecEncodeArm>> =
        (0usize..vec_children.len()).map(|_| None).collect();
    let mut map_arm_data: Vec<Option<EnumMapEncodeArm>> =
        (0usize..map_children.len()).map(|_| None).collect();

    let mut variant_index_arms: Vec<TokenStream2> = Vec::new();
    let mut variant_head_arms: Vec<TokenStream2> = Vec::new();
    let mut variant_tag_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_arms: Vec<TokenStream2> = Vec::new();
    let mut payload_seq_arms: Vec<TokenStream2> = Vec::new();
    let mut tuple_arms: Vec<TokenStream2> = Vec::new();
    let mut fields_arms: Vec<TokenStream2> = Vec::new();
    let mut field_begin_arms: Vec<TokenStream2> = Vec::new();
    let mut field_seq_arms: Vec<TokenStream2> = Vec::new();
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
                            value: ::abs_denco::message::ValueRef::Null,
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
                match element.wire {
                    // P3-5c：newtype payload 是可即时拷贝的借用 leaf。
                    WireShape::BorrowedStr | WireShape::BorrowedBytes { .. } => {
                        let elem = crate::schema_::borrowed_leaf_from_wire_(element.wire)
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
                        let value_expr = if kind == LeafKind::Unit {
                            quote! { ::abs_denco::message::ValueRef::Null }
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
                    WireShape::VecLeaf {
                        container,
                        kind,
                        elem_optional,
                    } => {
                        let kind_tokens = kind.token_kind();
                        payload_arms.push(quote! {
                        #variant_index => {
                            #bindings
                            let __len = __inner.len();
                            self.state_ = #state_ident::PayloadSeq(#variant_index, 0usize);
                            return ::abs_denco::message::EncodeAction::WriteSeqBegin { count: __len };
                        }
                    });
                        let element =
                            enum_seq_element_expr_(kind, elem_optional, quote! { __elem });
                        let elem_ref =
                            container.elem_ref_expr_(quote! { __inner }, quote! { __offset });
                        payload_seq_arms.push(quote! {
                        #variant_index => {
                            #bindings
                            if __offset < __inner.len() {
                                let __elem = #elem_ref;
                                self.state_ = #state_ident::PayloadSeq(#variant_index, __offset + 1usize);
                                return ::abs_denco::message::EncodeAction::WriteValue {
                                    kind: #kind_tokens,
                                    value: #element,
                                };
                            }
                            self.state_ = #state_ident::UnionEnd;
                            return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                        }
                    });
                    }
                    // P3-5c/c2a：newtype payload 是借用切片（leaf 元素）——payload
                    // 直接按 `&'a [T]` 的长度/下标写出序列。
                    WireShape::BorrowedSliceLeaf { kind, mutable: _ } => {
                        let kind_tokens = kind.token_kind();
                        payload_arms.push(quote! {
                            #variant_index => {
                                #bindings
                                let __len = __inner.len();
                                self.state_ = #state_ident::PayloadSeq(#variant_index, 0usize);
                                return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                    count: __len,
                                };
                            }
                        });
                        let element = enum_seq_element_expr_(kind, false, quote! { __elem });
                        payload_seq_arms.push(quote! {
                            #variant_index => {
                                #bindings
                                if __offset < __inner.len() {
                                    let __elem = &__inner[__offset];
                                    self.state_ = #state_ident::PayloadSeq(
                                        #variant_index,
                                        __offset + 1usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteValue {
                                        kind: #kind_tokens,
                                        value: #element,
                                    };
                                }
                                self.state_ = #state_ident::UnionEnd;
                                return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                            }
                        });
                    }
                    // P3-5c/c2c：借用切片（用户类型元素 `&'a [Inner]`）复用每元素
                    // 子 generator；`&'a [T]` 没有容器 allocator，元素引用用下标取。
                    WireShape::VecUser { .. } | WireShape::SliceUser { .. } => {
                        let context = EnumChildContext::Newtype(variant_index);
                        let ordinal = enum_vec_ordinal_(&vec_children, context)
                            .expect("序列容器子机必须存在");
                        let (elem_ref, elem_optional) = match element.wire {
                            WireShape::VecUser {
                                container,
                                elem_optional,
                            } => (
                                container.elem_ref_expr_(quote! { __vec }, quote! { __offset }),
                                elem_optional,
                            ),
                            _ => (quote! { &__vec[__offset] }, false),
                        };
                        payload_arms.push(quote! {
                            #variant_index => {
                                #bindings
                                let __len = __inner.len();
                                self.state_ = #state_ident::PayloadVecStart(#ordinal, 0usize);
                                return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                    count: __len,
                                };
                            }
                        });
                        vec_arm_data[ordinal] = Some(EnumVecEncodeArm {
                            bindings: bindings.clone(),
                            access: quote! { __inner },
                            elem_ref,
                            elem_optional,
                            after: quote! {
                                self.state_ = #state_ident::UnionEnd;
                                return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                            },
                        });
                    }
                    WireShape::MapLeaf { .. } | WireShape::MapUser { .. } => {
                        let context = EnumChildContext::Newtype(variant_index);
                        let ordinal =
                            enum_map_ordinal_(&map_children, context).expect("map 子机必须存在");
                        payload_arms.push(quote! {
                            #variant_index => {
                                #bindings
                                let __len = __inner.len();
                                self.state_ = #state_ident::PayloadMapEntry(#ordinal, 0usize);
                                return ::abs_denco::message::EncodeAction::WriteMapBegin {
                                    count: __len,
                                };
                            }
                        });
                        map_arm_data[ordinal] = Some(EnumMapEncodeArm {
                            bindings: bindings.clone(),
                            access: quote! { __inner },
                            after: quote! {
                                self.state_ = #state_ident::UnionEnd;
                                return ::abs_denco::message::EncodeAction::WriteMapEnd;
                            },
                        });
                    }
                    WireShape::WrappedLeaf { kind, .. } => {
                        let kind_tokens = kind.token_kind();
                        let value_expr = if kind == LeafKind::Unit {
                            quote! { ::abs_denco::message::ValueRef::Null }
                        } else {
                            leaf_payload_from_ref_(kind, quote! { (&**__inner) })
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
                    WireShape::ArrayUser { .. }
                    | WireShape::OwnedSliceUser { .. }
                    | WireShape::NestedSeq { .. }
                    | WireShape::VecMap { .. }
                    | WireShape::MapNestedSeq { .. } => {
                        return Err(Error::new_spanned(
                            &element.ty,
                            "denco derive 暂不支持 enum newtype payload 为固定数组/切片/owned 切片/嵌套序列/map 序列（当前 payload 容器支持 Vec/序列容器、自由 map 与 Box/Rc/Arc 包装容器）",
                        ));
                    }
                    // P3-5c/C3(c-1)：newtype payload 是定长数组（leaf 元素）。
                    WireShape::ArrayLeaf { kind, len } => {
                        let kind_tokens = kind.token_kind();
                        payload_arms.push(quote! {
                            #variant_index => {
                                #bindings
                                self.state_ = #state_ident::PayloadSeq(#variant_index, 0usize);
                                return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                    count: #len,
                                };
                            }
                        });
                        let value_expr = enum_seq_element_expr_(kind, false, quote! { __elem });
                        payload_seq_arms.push(quote! {
                            #variant_index => {
                                #bindings
                                if __offset < #len {
                                    let __elem = &__inner[__offset];
                                    self.state_ = #state_ident::PayloadSeq(
                                        #variant_index,
                                        __offset + 1usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteValue {
                                        kind: #kind_tokens,
                                        value: #value_expr,
                                    };
                                }
                                self.state_ = #state_ident::UnionEnd;
                                return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                            }
                        });
                    }
                    // P3-5c/C3(c-1)：newtype payload 是 owned 切片
                    // （`Box<[T],A>` / `Rc<[T],A>` / `Arc<[T],A>`，leaf 元素）。
                    WireShape::OwnedSlice { container: _, kind } => {
                        let kind_tokens = kind.token_kind();
                        if kind == LeafKind::Bytes {
                            // `Box<[u8]>` 等映射 Bytes 单值。
                            payload_arms.push(quote! {
                                #variant_index => {
                                    #bindings
                                    self.state_ = #state_ident::UnionEnd;
                                    return ::abs_denco::message::EncodeAction::WriteValue {
                                        kind: ::abs_denco::message::TokenKind::Bytes,
                                        value: ::abs_denco::message::ValueRef::Bytes(
                                            &**__inner,
                                        ),
                                    };
                                }
                            });
                        } else {
                            payload_arms.push(quote! {
                                #variant_index => {
                                    #bindings
                                    let __len = __inner.len();
                                    self.state_ =
                                        #state_ident::PayloadSeq(#variant_index, 0usize);
                                    return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                        count: __len,
                                    };
                                }
                            });
                            let value_expr = enum_seq_element_expr_(kind, false, quote! { __elem });
                            payload_seq_arms.push(quote! {
                                #variant_index => {
                                    #bindings
                                    if __offset < __inner.len() {
                                        let __elem = &__inner[__offset];
                                        self.state_ = #state_ident::PayloadSeq(
                                            #variant_index,
                                            __offset + 1usize,
                                        );
                                        return ::abs_denco::message::EncodeAction::WriteValue {
                                            kind: #kind_tokens,
                                            value: #value_expr,
                                        };
                                    }
                                    self.state_ = #state_ident::UnionEnd;
                                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                                }
                            });
                        }
                    }
                    WireShape::UserType | WireShape::WrappedUser { .. } => {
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
                    match element.wire {
                        // P3-5c：tuple payload 元素是可即时拷贝的借用 leaf。
                        WireShape::BorrowedStr | WireShape::BorrowedBytes { .. } => {
                            let elem = crate::schema_::borrowed_leaf_from_wire_(element.wire)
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
                                    return ::abs_denco::message::EncodeAction::WriteValue {
                                        kind: #kind_tokens,
                                        value: #value_expr,
                                    };
                                }
                            });
                        }
                        // P3-5c/c2c：借用切片（用户类型元素）复用每元素子 generator。
                        WireShape::VecUser { .. } | WireShape::SliceUser { .. } => {
                            let context = EnumChildContext::Tuple(variant_index, element_index);
                            let ordinal = enum_vec_ordinal_(&vec_children, context)
                                .expect("序列容器子机必须存在");
                            let binding = format_ident!("__e{}", element_index);
                            let (elem_ref, elem_optional) = match element.wire {
                                WireShape::VecUser {
                                    container,
                                    elem_optional,
                                } => (
                                    container.elem_ref_expr_(quote! { __vec }, quote! { __offset }),
                                    elem_optional,
                                ),
                                _ => (quote! { &__vec[__offset] }, false),
                            };
                            element_arms.push(quote! {
                                #element_index => {
                                    #bindings
                                    let __len = #binding.len();
                                    self.state_ =
                                        #state_ident::PayloadVecStart(#ordinal, 0usize);
                                    return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                        count: __len,
                                    };
                                }
                            });
                            vec_arm_data[ordinal] = Some(EnumVecEncodeArm {
                                bindings: bindings.clone(),
                                access: quote! { #binding },
                                elem_ref,
                                elem_optional,
                                after: quote! {
                                    self.state_ = #state_ident::TupleValue(
                                        #variant_index,
                                        #element_index + 1usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                                },
                            });
                        }
                        WireShape::VecLeaf {
                            container,
                            kind: _,
                            elem_optional,
                        } => {
                            let context = EnumChildContext::Tuple(variant_index, element_index);
                            let ordinal = enum_vec_ordinal_(&vec_children, context)
                                .expect("序列容器子机必须存在");
                            let binding = format_ident!("__e{}", element_index);
                            element_arms.push(quote! {
                                #element_index => {
                                    #bindings
                                    let __len = #binding.len();
                                    self.state_ =
                                        #state_ident::PayloadVecStart(#ordinal, 0usize);
                                    return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                        count: __len,
                                    };
                                }
                            });
                            vec_arm_data[ordinal] = Some(EnumVecEncodeArm {
                                bindings: bindings.clone(),
                                access: quote! { #binding },
                                elem_ref: container
                                    .elem_ref_expr_(quote! { __vec }, quote! { __offset }),
                                elem_optional,
                                after: quote! {
                                    self.state_ = #state_ident::TupleValue(
                                        #variant_index,
                                        #element_index + 1usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                                },
                            });
                        }
                        // P3-5c/c2b：tuple 元素是借用切片（leaf 元素）——按
                        // `&'a [T]` 长度/下标写序列。
                        WireShape::BorrowedSliceLeaf { .. } => {
                            let context = EnumChildContext::Tuple(variant_index, element_index);
                            let ordinal = enum_vec_ordinal_(&vec_children, context)
                                .expect("序列容器必须存在");
                            let binding = format_ident!("__e{}", element_index);
                            element_arms.push(quote! {
                                #element_index => {
                                    #bindings
                                    let __len = #binding.len();
                                    self.state_ =
                                        #state_ident::PayloadVecStart(#ordinal, 0usize);
                                    return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                        count: __len,
                                    };
                                }
                            });
                            vec_arm_data[ordinal] = Some(EnumVecEncodeArm {
                                bindings: bindings.clone(),
                                access: quote! { #binding },
                                elem_ref: quote! { &__vec[__offset] },
                                elem_optional: false,
                                after: quote! {
                                    self.state_ = #state_ident::TupleValue(
                                        #variant_index,
                                        #element_index + 1usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                                },
                            });
                        }
                        WireShape::MapLeaf { .. } | WireShape::MapUser { .. } => {
                            let context = EnumChildContext::Tuple(variant_index, element_index);
                            let ordinal = enum_map_ordinal_(&map_children, context)
                                .expect("map 子机必须存在");
                            let binding = format_ident!("__e{}", element_index);
                            element_arms.push(quote! {
                                #element_index => {
                                    #bindings
                                    let __len = #binding.len();
                                    self.state_ =
                                        #state_ident::PayloadMapEntry(#ordinal, 0usize);
                                    return ::abs_denco::message::EncodeAction::WriteMapBegin {
                                        count: __len,
                                    };
                                }
                            });
                            map_arm_data[ordinal] = Some(EnumMapEncodeArm {
                                bindings: bindings.clone(),
                                access: quote! { #binding },
                                after: quote! {
                                    self.state_ = #state_ident::TupleValue(
                                        #variant_index,
                                        #element_index + 1usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteMapEnd;
                                },
                            });
                        }
                        WireShape::WrappedLeaf { kind, .. } => {
                            let kind_tokens = kind.token_kind();
                            let binding = format_ident!("__e{}", element_index);
                            let value_expr = if kind == LeafKind::Unit {
                                quote! { ::abs_denco::message::ValueRef::Null }
                            } else {
                                leaf_payload_from_ref_(kind, quote! { (&**#binding) })
                            };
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
                        WireShape::ArrayLeaf { .. }
                        | WireShape::ArrayUser { .. }
                        | WireShape::OwnedSlice { .. }
                        | WireShape::OwnedSliceUser { .. }
                        | WireShape::NestedSeq { .. }
                        | WireShape::VecMap { .. }
                        | WireShape::MapNestedSeq { .. } => {
                            return Err(Error::new_spanned(
                                &element.ty,
                                "denco derive 暂不支持 tuple variant 元素为固定数组/owned 切片/借用容器/嵌套序列/map 序列（当前 payload 支持 Vec/序列容器、自由 map、Box/Rc/Arc 包装与借用 leaf/借用切片）",
                            ));
                        }
                        WireShape::UserType | WireShape::WrappedUser { .. } => {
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
                                            value: ::abs_denco::message::ValueRef::Null,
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
                    match field.wire {
                        // P3-5c：struct variant 字段是可即时拷贝的借用 leaf
                        // （`V { text: &'a str }`，含 `Option<&'a str>`）。
                        WireShape::BorrowedStr | WireShape::BorrowedBytes { .. } => {
                            let elem = crate::schema_::borrowed_leaf_from_wire_(field.wire)
                                .expect("借用 leaf 形态必须可识别");
                            let kind = elem.leaf_kind_();
                            let kind_tokens = kind.token_kind();
                            let value_expr = if field.presence == Presence::Optional {
                                let payload_expr = leaf_payload_from_ref_(kind, quote! { __inner });
                                quote! {
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__inner) => #payload_expr,
                                        ::core::option::Option::None => {
                                            ::abs_denco::message::ValueRef::Null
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
                        WireShape::VecBorrowedLeaf { .. }
                        | WireShape::ArrayBorrowedLeaf { .. }
                        | WireShape::WrappedBorrowedLeaf { .. } => {
                            return Err(Error::new_spanned(
                                &field.ty,
                                "denco derive 暂不支持 enum struct variant 字段的借用容器（`Vec<&'a str>` 等字段留后续阶段；`&'a str` / `&'a [u8]` 已支持）",
                            ));
                        }
                        // P3-5c/c2c：借用切片（用户类型元素）复用每元素子 generator。
                        WireShape::VecUser { .. } | WireShape::SliceUser { .. } => {
                            let context = EnumChildContext::StructField(variant_index, field_index);
                            let ordinal = enum_vec_ordinal_(&vec_children, context)
                                .expect("序列容器子机必须存在");
                            let (elem_ref, elem_optional) = match field.wire {
                                WireShape::VecUser {
                                    container,
                                    elem_optional,
                                } => (
                                    container.elem_ref_expr_(quote! { __vec }, quote! { __offset }),
                                    elem_optional,
                                ),
                                _ => (quote! { &__vec[__offset] }, false),
                            };
                            dispatch_arms.push(quote! {
                                #field_index => {
                                    self.state_ =
                                        #state_ident::FieldBegin(#variant_index, #field_index);
                                    return ::abs_denco::message::EncodeAction::WriteFieldBegin {
                                        field: #field_ref,
                                        key_width: __tag_width,
                                    };
                                }
                            });
                            let optional = field.presence == Presence::Optional;
                            let begin_body = if optional {
                                quote! {
                                    #bindings
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__vec) => {
                                            let __len = __vec.len();
                                            self.state_ = #state_ident::PayloadVecStart(
                                                #ordinal,
                                                0usize,
                                            );
                                            return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                                count: __len,
                                            };
                                        }
                                        ::core::option::Option::None => {
                                            self.state_ = #state_ident::FieldEnd(
                                                #variant_index,
                                                #field_index,
                                            );
                                            return ::abs_denco::message::EncodeAction::WriteValue {
                                                kind: ::abs_denco::message::TokenKind::Unit,
                                                value: ::abs_denco::message::ValueRef::Null,
                                            };
                                        }
                                    }
                                }
                            } else {
                                quote! {
                                    #bindings
                                    let __vec = #binding;
                                    let __len = __vec.len();
                                    self.state_ =
                                        #state_ident::PayloadVecStart(#ordinal, 0usize);
                                    return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                        count: __len,
                                    };
                                }
                            };
                            field_begin_arms.push(quote! {
                                (#variant_index, #field_index) => { #begin_body }
                            });
                            let access = if optional {
                                quote! {
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__vec) => __vec,
                                        ::core::option::Option::None => {
                                            return ::abs_denco::message::EncodeAction::Done;
                                        }
                                    }
                                }
                            } else {
                                quote! { #binding }
                            };
                            vec_arm_data[ordinal] = Some(EnumVecEncodeArm {
                                bindings: bindings.clone(),
                                access,
                                elem_ref,
                                elem_optional,
                                after: quote! {
                                    self.state_ = #state_ident::FieldEnd(
                                        #variant_index,
                                        #field_index,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                                },
                            });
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
                        }
                        WireShape::MapLeaf { .. } | WireShape::MapUser { .. } => {
                            let context = EnumChildContext::StructField(variant_index, field_index);
                            let ordinal = enum_map_ordinal_(&map_children, context)
                                .expect("map 子机必须存在");
                            dispatch_arms.push(quote! {
                                #field_index => {
                                    self.state_ =
                                        #state_ident::FieldBegin(#variant_index, #field_index);
                                    return ::abs_denco::message::EncodeAction::WriteFieldBegin {
                                        field: #field_ref,
                                        key_width: __tag_width,
                                    };
                                }
                            });
                            let optional = field.presence == Presence::Optional;
                            let begin_body = if optional {
                                quote! {
                                    #bindings
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__map) => {
                                            let __len = __map.len();
                                            self.state_ = #state_ident::PayloadMapEntry(
                                                #ordinal,
                                                0usize,
                                            );
                                            return ::abs_denco::message::EncodeAction::WriteMapBegin {
                                                count: __len,
                                            };
                                        }
                                        ::core::option::Option::None => {
                                            self.state_ = #state_ident::FieldEnd(
                                                #variant_index,
                                                #field_index,
                                            );
                                            return ::abs_denco::message::EncodeAction::WriteValue {
                                                kind: ::abs_denco::message::TokenKind::Unit,
                                                value: ::abs_denco::message::ValueRef::Null,
                                            };
                                        }
                                    }
                                }
                            } else {
                                quote! {
                                    #bindings
                                    let __map = #binding;
                                    let __len = __map.len();
                                    self.state_ =
                                        #state_ident::PayloadMapEntry(#ordinal, 0usize);
                                    return ::abs_denco::message::EncodeAction::WriteMapBegin {
                                        count: __len,
                                    };
                                }
                            };
                            field_begin_arms.push(quote! {
                                (#variant_index, #field_index) => { #begin_body }
                            });
                            let access = if optional {
                                quote! {
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__map) => __map,
                                        ::core::option::Option::None => {
                                            return ::abs_denco::message::EncodeAction::Done;
                                        }
                                    }
                                }
                            } else {
                                quote! { #binding }
                            };
                            map_arm_data[ordinal] = Some(EnumMapEncodeArm {
                                bindings: bindings.clone(),
                                access,
                                after: quote! {
                                    self.state_ = #state_ident::FieldEnd(
                                        #variant_index,
                                        #field_index,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteMapEnd;
                                },
                            });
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
                        }
                        WireShape::WrappedLeaf { kind, .. } => {
                            let value_expr = if kind == LeafKind::Unit {
                                quote! { ::abs_denco::message::ValueRef::Null }
                            } else if field.presence == Presence::Optional {
                                let payload_expr =
                                    leaf_payload_from_ref_(kind, quote! { (&**__inner) });
                                quote! {
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__inner) => #payload_expr,
                                        ::core::option::Option::None => {
                                            ::abs_denco::message::ValueRef::Null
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
                        WireShape::Leaf(kind) => {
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
                        WireShape::VecLeaf {
                            container,
                            kind,
                            elem_optional,
                        } => {
                            let kind_tokens_vec = kind.token_kind();
                            dispatch_arms.push(quote! {
                                #field_index => {
                                    self.state_ = #state_ident::FieldBegin(#variant_index, #field_index);
                                    return ::abs_denco::message::EncodeAction::WriteFieldBegin {
                                        field: #field_ref,
                                        key_width: __tag_width,
                                    };
                                }
                            });
                            let begin_body = if field.presence == Presence::Optional {
                                quote! {
                                    #bindings
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__vec) => {
                                            let __len = __vec.len();
                                            self.state_ = #state_ident::FieldSeq(#variant_index, #field_index, 0usize);
                                            return ::abs_denco::message::EncodeAction::WriteSeqBegin { count: __len };
                                        }
                                        ::core::option::Option::None => {
                                            self.state_ = #state_ident::FieldEnd(#variant_index, #field_index);
                                            return ::abs_denco::message::EncodeAction::WriteValue {
                                                kind: #kind_tokens_vec,
                                                value: ::abs_denco::message::ValueRef::Null,
                                            };
                                        }
                                    }
                                }
                            } else {
                                quote! {
                                    #bindings
                                    let __len = #binding.len();
                                    self.state_ = #state_ident::FieldSeq(#variant_index, #field_index, 0usize);
                                    return ::abs_denco::message::EncodeAction::WriteSeqBegin { count: __len };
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
                                            self.state_ = #state_ident::FieldEnd(#variant_index, #field_index);
                                            return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                                        }
                                    }
                                }
                            } else {
                                quote! { #binding }
                            };
                            let element =
                                enum_seq_element_expr_(kind, elem_optional, quote! { __elem });
                            let elem_ref = container
                                .elem_ref_expr_(quote! { __vec }, quote! { __field_offset });
                            field_seq_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    #bindings
                                    let __vec = #vec_access;
                                    if __field_offset < __vec.len() {
                                        let __elem = #elem_ref;
                                        self.state_ = #state_ident::FieldSeq(
                                            #variant_index,
                                            #field_index,
                                            __field_offset + 1usize,
                                        );
                                        return ::abs_denco::message::EncodeAction::WriteValue {
                                            kind: #kind_tokens_vec,
                                            value: #element,
                                        };
                                    }
                                    self.state_ = #state_ident::FieldEnd(#variant_index, #field_index);
                                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                                }
                            });
                            field_end_arms.push(quote! {
                                (#variant_index, #field_index) => {
                                    #bindings
                                    self.state_ = #state_ident::Fields(#variant_index, #field_index + 1usize);
                                    return ::abs_denco::message::EncodeAction::WriteFieldEnd;
                                }
                            });
                        }
                        // P3-5c/c2a：struct variant 字段是借用切片（leaf 元素）——
                        // payload 直接按 `&'a [T]` 的长度/下标写出序列。
                        WireShape::BorrowedSliceLeaf { kind, mutable: _ } => {
                            let kind_tokens_vec = kind.token_kind();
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
                            let optional = field.presence == Presence::Optional;
                            let begin_body = if optional {
                                quote! {
                                    #bindings
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__vec) => {
                                            let __len = __vec.len();
                                            self.state_ = #state_ident::FieldSeq(
                                                #variant_index,
                                                #field_index,
                                                0usize,
                                            );
                                            return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                                count: __len,
                                            };
                                        }
                                        ::core::option::Option::None => {
                                            self.state_ = #state_ident::FieldEnd(
                                                #variant_index,
                                                #field_index,
                                            );
                                            return ::abs_denco::message::EncodeAction::WriteValue {
                                                kind: #kind_tokens_vec,
                                                value: ::abs_denco::message::ValueRef::Null,
                                            };
                                        }
                                    }
                                }
                            } else {
                                quote! {
                                    #bindings
                                    let __len = #binding.len();
                                    self.state_ = #state_ident::FieldSeq(
                                        #variant_index,
                                        #field_index,
                                        0usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                        count: __len,
                                    };
                                }
                            };
                            field_begin_arms.push(quote! {
                                (#variant_index, #field_index) => { #begin_body }
                            });
                            let vec_access = if optional {
                                quote! {
                                    match #binding.as_ref() {
                                        ::core::option::Option::Some(__vec) => __vec,
                                        ::core::option::Option::None => {
                                            self.state_ = #state_ident::FieldEnd(
                                                #variant_index,
                                                #field_index,
                                            );
                                            return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                                        }
                                    }
                                }
                            } else {
                                quote! { #binding }
                            };
                            let element = enum_seq_element_expr_(kind, false, quote! { __elem });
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
                                        return ::abs_denco::message::EncodeAction::WriteValue {
                                            kind: #kind_tokens_vec,
                                            value: #element,
                                        };
                                    }
                                    self.state_ = #state_ident::FieldEnd(
                                        #variant_index,
                                        #field_index,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                                }
                            });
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
                        }
                        WireShape::UserType | WireShape::WrappedUser { .. } => {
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
    let payload_vec_start_arms =
        build_enum_payload_vec_start_arms_(&vec_children, &vec_arm_data, &state_ident);
    let payload_vec_child_arms = build_enum_payload_vec_child_arms_(&vec_children, &state_ident);
    let payload_vec_ack_arms = build_enum_payload_vec_ack_arms_(&vec_children);
    let payload_map_entry_arms =
        build_enum_payload_map_entry_arms_(&map_children, &map_arm_data, &state_ident);
    let payload_map_child_arms = build_enum_payload_map_child_arms_(&map_children, &state_ident);
    let payload_map_ack_arms = build_enum_payload_map_ack_arms_(&map_children);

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
            PayloadSeq(usize, usize),
            PayloadVecStart(usize, usize),
            PayloadVecChild(usize, usize),
            PayloadMapEntry(usize, usize),
            PayloadMapChild(usize, usize),
            /// batch 7：payload 容器子 generator 正在输出（`Done` 后按位置收尾）。
            PayloadMachineActive(usize),
            TupleValue(usize, usize),
            Fields(usize, usize),
            FieldBegin(usize, usize),
            FieldSeq(usize, usize, usize),
            FieldEnd(usize, usize),
            ChildPayload(usize),
            ChildTuple(usize, usize),
            ChildStructBegin(usize, usize),
            ChildStructActive(usize, usize),
            UnionEnd,
            Done,
        }

        #[allow(non_camel_case_types)]
        struct #encoder_ident<'v, #(#encode_generic_params),*> {
            value_: &'v #self_ty,
            config_: ::abs_denco::message::MessageConfig,
            state_: #state_ident,
            variant_: usize,
            #(#all_child_slot_decls)*
        }

        impl<'v, #(#encode_generic_params),*> #encoder_ident<'v, #(#encode_generic_args),*> {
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
        {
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
                        #state_ident::PayloadSeq(__variant, __offset) => match __variant {
                            #(#payload_seq_arms)*
                            _ => return EncodeAction::Done,
                        },
                        #state_ident::PayloadVecStart(__ordinal, __offset) => {
                            match __ordinal {
                                #(#payload_vec_start_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::PayloadVecChild(__ordinal, __offset) => {
                            match __ordinal {
                                #(#payload_vec_child_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::PayloadMapEntry(__ordinal, __entry) => {
                            match __ordinal {
                                #(#payload_map_entry_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
                        #state_ident::PayloadMapChild(__ordinal, __entry) => {
                            match __ordinal {
                                #(#payload_map_child_arms)*
                                _ => return EncodeAction::Done,
                            }
                        }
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
                        #state_ident::FieldSeq(__variant, __field, __field_offset) => {
                            match (__variant, __field) {
                                #(#field_seq_arms)*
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
                    #state_ident::PayloadVecChild(__ordinal, _) => match __ordinal {
                        #(#payload_vec_ack_arms)*
                        _ => {}
                    },
                    #state_ident::PayloadMapChild(__ordinal, _) => match __ordinal {
                        #(#payload_map_ack_arms)*
                        _ => {}
                    },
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

        impl<#(#user_encode_params),*> #self_ty {
            /// 构造借用 `self` 的格式无关编码 generator。
            ///
            /// `config` 为复合层消息策略（`Option` 表示决定 `None` 字段是否
            /// 省略；编码侧由 generator 执行）。
            #[automatically_derived]
            pub fn #encoder_name<'v>(
                &'v self,
                config: &::abs_denco::message::MessageConfig,
            ) -> impl ::abs_denco::message::TrMessageEncoder<'v> + use<#use_tokens> {
                #encoder_ident::new_(self, *config, #(#all_child_ctor_args),*)
            }
        }
    })
}

/// 生成 enum payload 序列容器（统一状态机）的起始臂。
fn build_enum_payload_vec_start_arms_(
    vec_children: &[EnumVecChild],
    arm_data: &[Option<EnumVecEncodeArm>],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut out = Vec::new();
    for child in vec_children {
        let Some(arm) = arm_data[child.ordinal].as_ref() else {
            continue;
        };
        let ordinal = child.ordinal;
        let bindings = &arm.bindings;
        let access = &arm.access;
        let elem_ref = &arm.elem_ref;
        let after = &arm.after;
        let body = if let Some(kind) = child.kind {
            let kind_tokens = kind.token_kind();
            let element_expr = enum_seq_element_expr_(kind, arm.elem_optional, quote! { __elem });
            quote! {
                if __offset < __vec.len() {
                    let __elem = #elem_ref;
                    let __element = #element_expr;
                    self.state_ =
                        #state_ident::PayloadVecStart(#ordinal, __offset + 1usize);
                    return ::abs_denco::message::EncodeAction::WriteValue {
                        kind: #kind_tokens,
                        value: __element,
                    };
                }
                #after
            }
        } else if child.user_ty.is_some() {
            let slot = &child.slot_ident;
            let factory_slot = &child.factory_slot;
            let create_child = if arm.elem_optional {
                quote! {
                    match __elem {
                        ::core::option::Option::Some(__inner) => {
                            self.#slot = ::core::option::Option::Some(
                                (self.#factory_slot)(__inner, &self.config_),
                            );
                        }
                        ::core::option::Option::None => {
                            self.state_ = #state_ident::PayloadVecStart(
                                #ordinal,
                                __offset + 1usize,
                            );
                            return ::abs_denco::message::EncodeAction::WriteValue {
                                kind: ::abs_denco::message::TokenKind::Unit,
                                value: ::abs_denco::message::ValueRef::Null,
                            };
                        }
                    }
                }
            } else {
                quote! {
                    self.#slot = ::core::option::Option::Some(
                        (self.#factory_slot)(__elem, &self.config_),
                    );
                }
            };
            quote! {
                if __offset < __vec.len() {
                    let __elem = #elem_ref;
                    #create_child
                    self.state_ = #state_ident::PayloadVecChild(#ordinal, __offset);
                    continue;
                }
                #after
            }
        } else {
            continue;
        };
        out.push(quote! {
            #ordinal => {
                #bindings
                let __vec = #access;
                #body
            }
        });
    }
    out
}

/// 生成 enum payload 序列容器（用户类型元素）的子 generator 推进臂。
fn build_enum_payload_vec_child_arms_(
    vec_children: &[EnumVecChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    vec_children
        .iter()
        .filter(|child| child.user_ty.is_some())
        .map(|child| {
            let ordinal = child.ordinal;
            let slot = &child.slot_ident;
            quote! {
                #ordinal => {
                    let __action = match self.#slot.as_mut() {
                        ::core::option::Option::Some(__child) => __child.next(),
                        ::core::option::Option::None => {
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    };
                    if matches!(
                        __action,
                        ::abs_denco::message::EncodeAction::Done
                    ) {
                        let _ = self.#slot.take();
                        self.state_ = #state_ident::PayloadVecStart(
                            #ordinal,
                            __offset + 1usize,
                        );
                        continue;
                    }
                    return __action;
                }
            }
        })
        .collect()
}

/// 生成 enum payload 自由 map 容器的 entry 臂。
fn build_enum_payload_map_entry_arms_(
    map_children: &[EnumMapChild],
    arm_data: &[Option<EnumMapEncodeArm>],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut out = Vec::new();
    for child in map_children {
        let Some(arm) = arm_data[child.ordinal].as_ref() else {
            continue;
        };
        let ordinal = child.ordinal;
        let bindings = &arm.bindings;
        let access = &arm.access;
        let after = &arm.after;
        let key_tokens = child.key.token_kind();
        let key_expr = leaf_payload_from_ref_(child.key, quote! { __key });
        let header = quote! {
            #bindings
            let __map = #access;
            let __len = __map.len();
            if __entry >= __len {
                #after
            }
            let Some((__key, __entry_value)) = __map.iter().nth(__entry) else {
                #after
            };
        };
        let Some(value_kind) = child.value else {
            let Some(_user_ty) = child.user_ty.as_ref() else {
                continue;
            };
            let slot = &child.slot_ident;
            let factory_slot = &child.factory_slot;
            out.push(quote! {
                #ordinal => {
                    #header
                    self.#slot = ::core::option::Option::Some(
                        (self.#factory_slot)(__entry_value, &self.config_),
                    );
                    self.state_ = #state_ident::PayloadMapChild(#ordinal, __entry);
                    return ::abs_denco::message::EncodeAction::WriteEntryBegin {
                        kind: #key_tokens,
                        value: #key_expr,
                    };
                }
            });
            continue;
        };
        let value_tokens = value_kind.token_kind();
        let value_expr = if value_kind == LeafKind::Unit {
            quote! { ::abs_denco::message::ValueRef::Null }
        } else {
            leaf_payload_from_ref_(value_kind, quote! { __entry_value })
        };
        out.push(quote! {
            #ordinal => {
                #header
                self.state_ =
                    #state_ident::PayloadMapEntry(#ordinal, __entry + 1usize);
                return ::abs_denco::message::EncodeAction::WriteEntry {
                    key_kind: #key_tokens,
                    key: #key_expr,
                    value_kind: #value_tokens,
                    value: #value_expr,
                };
            }
        });
    }
    out
}

/// 生成 enum payload 自由 map 容器的用户类型 value 子 generator 推进臂。
fn build_enum_payload_map_child_arms_(
    map_children: &[EnumMapChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    map_children
        .iter()
        .filter(|child| child.user_ty.is_some())
        .map(|child| {
            let ordinal = child.ordinal;
            let slot = &child.slot_ident;
            quote! {
                #ordinal => {
                    let __action = match self.#slot.as_mut() {
                        ::core::option::Option::Some(__child) => __child.next(),
                        ::core::option::Option::None => {
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    };
                    if matches!(
                        __action,
                        ::abs_denco::message::EncodeAction::Done
                    ) {
                        let _ = self.#slot.take();
                        self.state_ =
                            #state_ident::PayloadMapEntry(#ordinal, __entry + 1usize);
                        return ::abs_denco::message::EncodeAction::WriteEntryEnd;
                    }
                    return __action;
                }
            }
        })
        .collect()
}

/// 生成 enum payload 序列容器子 generator 的 ack 转发臂。
fn build_enum_payload_vec_ack_arms_(vec_children: &[EnumVecChild]) -> Vec<TokenStream2> {
    vec_children
        .iter()
        .filter(|child| child.user_ty.is_some())
        .map(|child| {
            let ordinal = child.ordinal;
            let slot = &child.slot_ident;
            quote! {
                #ordinal => {
                    if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                        __child.ack(__ack);
                    }
                }
            }
        })
        .collect()
}

/// 生成 enum payload 自由 map 用户类型 value 子 generator 的 ack 转发臂。
fn build_enum_payload_map_ack_arms_(map_children: &[EnumMapChild]) -> Vec<TokenStream2> {
    map_children
        .iter()
        .filter(|child| child.user_ty.is_some())
        .map(|child| {
            let ordinal = child.ordinal;
            let slot = &child.slot_ident;
            quote! {
                #ordinal => {
                    if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                        __child.ack(__ack);
                    }
                }
            }
        })
        .collect()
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

/// 生成 enum payload 序列元素的 `ValueRef` 表达式。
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

/// 生成 VecUser 字段访问容器引用的表达式（在 `next` 内使用）。
fn vec_access_expr_(child: &StructVecChild) -> TokenStream2 {
    let field_ident = &child.field_ident;
    if child.field_optional {
        quote! {
            match __value.#field_ident.as_ref() {
                ::core::option::Option::Some(__vec) => __vec,
                ::core::option::Option::None => {
                    return ::abs_denco::message::EncodeAction::Done;
                }
            }
        }
    } else {
        quote! { (&__value.#field_ident) }
    }
}

/// 生成 `VecBegin` 状态的推进（防御：正常由 ack 转 `VecSeq`）。
fn build_vec_begin_arms_(
    vec_children: &[StructVecChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    vec_children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            quote! {
                #field_index => {
                    self.state_ = #state_ident::VecSeq(#field_index);
                    continue;
                }
            }
        })
        .collect()
}

/// 生成 `VecSeq` 状态：写 `WriteSeqBegin`（None + Null 表示时写 null）。
fn build_vec_seq_arms_(vec_children: &[StructVecChild], state_ident: &Ident) -> Vec<TokenStream2> {
    vec_children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let field_ident = &child.field_ident;
            let body = if child.field_optional {
                quote! {
                    match __value.#field_ident.as_ref() {
                        ::core::option::Option::Some(__vec) => {
                            let __len = __vec.len();
                            self.state_ = #state_ident::VecStart(#field_index, 0usize);
                            return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                count: __len,
                            };
                        }
                        ::core::option::Option::None => {
                            self.state_ = #state_ident::FieldEnd(#field_index);
                            return ::abs_denco::message::EncodeAction::WriteValue {
                                kind: ::abs_denco::message::TokenKind::Unit,
                                value: ::abs_denco::message::ValueRef::Null,
                            };
                        }
                    }
                }
            } else {
                quote! {
                    let __vec = &__value.#field_ident;
                    let __len = __vec.len();
                    self.state_ = #state_ident::VecStart(#field_index, 0usize);
                    return ::abs_denco::message::EncodeAction::WriteSeqBegin { count: __len };
                }
            };
            quote! {
                #field_index => { #body }
            }
        })
        .collect()
}

/// 生成 `VecStart` 状态：为当前元素创建子 generator，或写显式 null。
fn build_vec_start_arms_(
    vec_children: &[StructVecChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    vec_children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let slot = &child.slot_ident;
            let factory_slot = &child.factory_slot;
            let vec_access = vec_access_expr_(child);
            let create_child = if child.elem_optional {
                quote! {
                    match __elem {
                        ::core::option::Option::Some(__inner) => {
                            self.#slot = ::core::option::Option::Some(
                                (self.#factory_slot)(__inner, &self.config_),
                            );
                        }
                        ::core::option::Option::None => {
                            self.state_ =
                                #state_ident::VecNext(#field_index, __offset + 1usize);
                            return ::abs_denco::message::EncodeAction::WriteValue {
                                kind: ::abs_denco::message::TokenKind::Unit,
                                value: ::abs_denco::message::ValueRef::Null,
                            };
                        }
                    }
                }
            } else {
                quote! {
                    self.#slot = ::core::option::Option::Some(
                        (self.#factory_slot)(__elem, &self.config_),
                    );
                }
            };
            let elem_ref = match child.access {
                UserSeqAccess::Container(container) => {
                    container.elem_ref_expr_(quote! { __vec }, quote! { __offset })
                }
                UserSeqAccess::SliceLike => quote! { &__vec[__offset] },
            };
            quote! {
                #field_index => {
                    let __vec = #vec_access;
                    if __offset < __vec.len() {
                        let __elem = #elem_ref;
                        #create_child
                        self.state_ = #state_ident::VecChild(#field_index, __offset);
                        continue;
                    }
                    self.state_ = #state_ident::FieldEnd(#field_index);
                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                }
            }
        })
        .collect()
}

/// 生成 `VecChild` 状态：推进子 generator；完成后进入 `VecNext`。
fn build_vec_child_arms_(
    vec_children: &[StructVecChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    vec_children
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
                        let _ = self.#slot.take();
                        self.state_ =
                            #state_ident::VecNext(#field_index, __offset + 1usize);
                        continue;
                    }
                    return __action;
                }
            }
        })
        .collect()
}

/// 生成 `VecNext` 状态：还有元素则回到 `VecStart`，否则写 `WriteSeqEnd`。
fn build_vec_next_arms_(vec_children: &[StructVecChild], state_ident: &Ident) -> Vec<TokenStream2> {
    vec_children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let vec_access = vec_access_expr_(child);
            quote! {
                #field_index => {
                    let __vec = #vec_access;
                    if __next < __vec.len() {
                        self.state_ = #state_ident::VecStart(#field_index, __next);
                        continue;
                    }
                    self.state_ = #state_ident::FieldEnd(#field_index);
                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                }
            }
        })
        .collect()
}

/// 生成 `VecBegin` 的 ack：`FieldBegin` 完成后进入 `VecSeq`。
fn build_vec_begin_ack_arms_(
    vec_children: &[StructVecChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    vec_children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            quote! {
                #field_index => {
                    if matches!(__ack, ::abs_denco::message::EncodeAck::FieldBegin) {
                        self.state_ = #state_ident::VecSeq(#field_index);
                    }
                }
            }
        })
        .collect()
}

/// 生成 `VecChild` 的 ack：转发给当前元素子 generator。
fn build_vec_child_ack_arms_(vec_children: &[StructVecChild]) -> Vec<TokenStream2> {
    vec_children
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
        .collect()
}

/// 数组字段的 `ArrayBegin` 状态（防御：正常由 ack 转 `ArraySeq`）。
fn build_array_begin_arms_encode_(
    arrays: &[(usize, Ident, usize, LeafKind, bool)],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    arrays
        .iter()
        .map(|(field_index, _field_ident, _len, _kind, _optional)| {
            quote! {
                #field_index => {
                    self.state_ = #state_ident::ArraySeq(#field_index);
                    continue;
                }
            }
        })
        .collect()
}

/// 数组字段的 `ArraySeq` 状态：写 `WriteSeqBegin`。
fn build_array_seq_arms_encode_(
    arrays: &[(usize, Ident, usize, LeafKind, bool)],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    arrays
        .iter()
        .map(|(field_index, _field_ident, len, _kind, _optional)| {
            quote! {
                #field_index => {
                    self.state_ = #state_ident::ArrayStart(#field_index, 0usize);
                    return ::abs_denco::message::EncodeAction::WriteSeqBegin { count: #len };
                }
            }
        })
        .collect()
}

/// 数组字段的 `ArrayStart` 状态：写当前元素或收尾。
fn build_array_start_arms_encode_(
    arrays: &[(usize, Ident, usize, LeafKind, bool)],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    arrays
        .iter()
        .map(|(field_index, field_ident, len, kind, optional)| {
            let kind_tokens = kind.token_kind();
            // `Option<[T; N]>` 的 Some 分支才进入本状态；数组引用要先从
            // `Option` 里取出，避免直接对 `Option` 下标。
            let array_ref = if *optional {
                quote! {
                    let __array = match __value.#field_ident.as_ref() {
                        ::core::option::Option::Some(__array) => __array,
                        ::core::option::Option::None => {
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    };
                }
            } else {
                quote! { let __array = (&__value.#field_ident); }
            };
            let value_expr = if *kind == LeafKind::Unit {
                quote! { ::abs_denco::message::ValueRef::Null }
            } else {
                leaf_payload_from_ref_(*kind, quote! { (&__array[__offset]) })
            };
            quote! {
                #field_index => {
                    #array_ref
                    if __offset < #len {
                        let __value_ref = #value_expr;
                        self.state_ = #state_ident::ArrayNext(#field_index, __offset + 1usize);
                        return ::abs_denco::message::EncodeAction::WriteValue {
                            kind: #kind_tokens,
                            value: __value_ref,
                        };
                    }
                    self.state_ = #state_ident::FieldEnd(#field_index);
                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                }
            }
        })
        .collect()
}

/// 数组字段的 `ArrayNext` 状态：继续下一个元素或收尾。
fn build_array_next_arms_encode_(
    arrays: &[(usize, Ident, usize, LeafKind, bool)],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    arrays
        .iter()
        .map(|(field_index, _field_ident, len, _kind, _optional)| {
            quote! {
                #field_index => {
                    if __offset < #len {
                        self.state_ = #state_ident::ArrayStart(#field_index, __offset);
                        continue;
                    }
                    self.state_ = #state_ident::FieldEnd(#field_index);
                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                }
            }
        })
        .collect()
}

/// 数组字段的 ack：`FieldBegin` 完成后进入 `ArraySeq`。
fn build_array_begin_ack_arms_encode_(
    arrays: &[(usize, Ident, usize, LeafKind, bool)],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    arrays
        .iter()
        .map(|(field_index, _field_ident, _len, _kind, _optional)| {
            quote! {
                #field_index => {
                    if matches!(__ack, ::abs_denco::message::EncodeAck::FieldBegin) {
                        self.state_ = #state_ident::ArraySeq(#field_index);
                    }
                }
            }
        })
        .collect()
}

/// 自由 map 字段：`MapBegin` 状态（防御：正常由 ack 转 `MapSeq`）。
fn build_map_begin_arms_encode_(fields: &[FieldSchema], state_ident: &Ident) -> Vec<TokenStream2> {
    fields
        .iter()
        .filter(|field| {
            field.presence != Presence::Skipped
                && matches!(
                    field.wire,
                    WireShape::MapLeaf { .. }
                        | WireShape::MapUser { .. }
                        | WireShape::MapNestedSeq { .. }
                )
        })
        .map(|field| {
            let field_index = field.index;
            quote! {
                #field_index => {
                    self.state_ = #state_ident::MapSeq(#field_index);
                    continue;
                }
            }
        })
        .collect()
}

/// 自由 map 字段的 map 引用表达式（可选字段先解出 `&Map`）。
fn map_ref_expr_(optional: bool, field_ident: &Ident) -> TokenStream2 {
    if optional {
        quote! {
            match __value.#field_ident.as_ref() {
                ::core::option::Option::Some(__map) => __map,
                ::core::option::Option::None => {
                    return ::abs_denco::message::EncodeAction::Done;
                }
            }
        }
    } else {
        quote! { (&__value.#field_ident) }
    }
}

/// 自由 map 字段：写 map 头并进入 entry 循环。
fn build_map_seq_arms_encode_(fields: &[FieldSchema], state_ident: &Ident) -> Vec<TokenStream2> {
    fields
        .iter()
        .filter(|field| {
            field.presence != Presence::Skipped
                && matches!(
                    field.wire,
                    WireShape::MapLeaf { .. }
                        | WireShape::MapUser { .. }
                        | WireShape::MapNestedSeq { .. }
                )
        })
        .map(|field| {
            let field_index = field.index;
            let field_ident = &field.ident;
            let next_state = match field.wire {
                WireShape::MapNestedSeq { .. } => {
                    quote! { #state_ident::MapNestedEntry(#field_index, 0usize) }
                }
                _ => quote! { #state_ident::MapEntry(#field_index, 0usize) },
            };
            let body = if field.presence == Presence::Optional {
                quote! {
                    match __value.#field_ident.as_ref() {
                        ::core::option::Option::Some(__map) => {
                            let __len = __map.len();
                            self.state_ = #next_state;
                            return ::abs_denco::message::EncodeAction::WriteMapBegin {
                                count: __len,
                            };
                        }
                        ::core::option::Option::None => {
                            self.state_ = #state_ident::FieldEnd(#field_index);
                            return ::abs_denco::message::EncodeAction::WriteValue {
                                kind: ::abs_denco::message::TokenKind::Unit,
                                value: ::abs_denco::message::ValueRef::Null,
                            };
                        }
                    }
                }
            } else {
                quote! {
                    let __map = &__value.#field_ident;
                    let __len = __map.len();
                    self.state_ = #next_state;
                    return ::abs_denco::message::EncodeAction::WriteMapBegin {
                        count: __len,
                    };
                }
            };
            quote! {
                #field_index => {
                    #body
                }
            }
        })
        .collect()
}

/// 自由 map 字段：写当前 entry（leaf value 用 `WriteEntry`，容器 value 用
/// `WriteEntryBegin` + 子 generator + `WriteEntryEnd`）。
fn build_map_entry_arms_encode_(
    fields: &[FieldSchema],
    map_children: &[StructMapChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped {
            continue;
        }
        let field_index = field.index;
        let field_ident = &field.ident;
        let map_ref = map_ref_expr_(field.presence == Presence::Optional, field_ident);
        match field.wire {
            WireShape::MapLeaf {
                container: _,
                key,
                value: value_kind,
            } => {
                let key_tokens = key.token_kind();
                let key_expr = leaf_payload_from_ref_(key, quote! { __key });
                let value_tokens = value_kind.token_kind();
                let value_expr = if value_kind == LeafKind::Unit {
                    quote! { ::abs_denco::message::ValueRef::Null }
                } else {
                    leaf_payload_from_ref_(value_kind, quote! { __entry_value })
                };
                arms.push(quote! {
                    #field_index => {
                        let __map = #map_ref;
                        let __len = __map.len();
                        if __entry >= __len {
                            self.state_ = #state_ident::MapEnd(#field_index);
                            continue;
                        }
                        let Some((__key, __entry_value)) =
                            __map.iter().nth(__entry)
                        else {
                            self.state_ = #state_ident::MapEnd(#field_index);
                            continue;
                        };
                        self.state_ =
                            #state_ident::MapEntryNext(#field_index, __entry + 1usize);
                        return ::abs_denco::message::EncodeAction::WriteEntry {
                            key_kind: #key_tokens,
                            key: #key_expr,
                            value_kind: #value_tokens,
                            value: #value_expr,
                        };
                    }
                });
            }
            WireShape::MapUser { container: _, key } => {
                let key_tokens = key.token_kind();
                let key_expr = leaf_payload_from_ref_(key, quote! { __key });
                let Some(child) = map_children
                    .iter()
                    .find(|child| child.field_index == field_index)
                else {
                    continue;
                };
                let slot = &child.slot_ident;
                let factory_slot = &child.factory_slot;
                arms.push(quote! {
                    #field_index => {
                        let __map = #map_ref;
                        let __len = __map.len();
                        if __entry >= __len {
                            self.state_ = #state_ident::MapEnd(#field_index);
                            continue;
                        }
                        let Some((__key, __entry_value)) =
                            __map.iter().nth(__entry)
                        else {
                            self.state_ = #state_ident::MapEnd(#field_index);
                            continue;
                        };
                        self.#slot = ::core::option::Option::Some(
                            (self.#factory_slot)(__entry_value, &self.config_),
                        );
                        self.state_ =
                            #state_ident::MapEntryChild(#field_index, __entry);
                        return ::abs_denco::message::EncodeAction::WriteEntryBegin {
                            kind: #key_tokens,
                            value: #key_expr,
                        };
                    }
                });
            }
            _ => {}
        }
    }
    arms
}

/// 自由 map 字段：推进用户类型 value 的子 generator。
fn build_map_entry_child_arms_encode_(
    fields: &[FieldSchema],
    map_children: &[StructMapChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for field in fields {
        if field.presence == Presence::Skipped || !matches!(field.wire, WireShape::MapUser { .. }) {
            continue;
        }
        let Some(child) = map_children
            .iter()
            .find(|child| child.field_index == field.index)
        else {
            continue;
        };
        let field_index = field.index;
        let slot = &child.slot_ident;
        arms.push(quote! {
            #field_index => {
                let __action = match self.#slot.as_mut() {
                    ::core::option::Option::Some(__child) => __child.next(),
                    ::core::option::Option::None => {
                        return ::abs_denco::message::EncodeAction::Done;
                    }
                };
                if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                    let _ = self.#slot.take();
                    self.state_ =
                        #state_ident::MapEntryNext(#field_index, __entry + 1usize);
                    return ::abs_denco::message::EncodeAction::WriteEntryEnd;
                }
                return __action;
            }
        });
    }
    arms
}

/// 自由 map 字段：推进到下一个 entry。
fn build_map_entry_next_arms_encode_(
    fields: &[FieldSchema],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    fields
        .iter()
        .filter(|field| {
            field.presence != Presence::Skipped
                && matches!(
                    field.wire,
                    WireShape::MapLeaf { .. } | WireShape::MapUser { .. }
                )
        })
        .map(|field| {
            let field_index = field.index;
            quote! {
                #field_index => {
                    self.state_ = #state_ident::MapEntry(#field_index, __next);
                    continue;
                }
            }
        })
        .collect()
}

/// 自由 map 字段：写 map 尾并回到字段尾。
fn build_map_end_arms_encode_(fields: &[FieldSchema], state_ident: &Ident) -> Vec<TokenStream2> {
    fields
        .iter()
        .filter(|field| {
            field.presence != Presence::Skipped
                && matches!(
                    field.wire,
                    WireShape::MapLeaf { .. }
                        | WireShape::MapUser { .. }
                        | WireShape::MapNestedSeq { .. }
                )
        })
        .map(|field| {
            let field_index = field.index;
            quote! {
                #field_index => {
                    self.state_ = #state_ident::FieldEnd(#field_index);
                    return ::abs_denco::message::EncodeAction::WriteMapEnd;
                }
            }
        })
        .collect()
}

/// 自由 map 字段的 `FieldBegin` ack：进入 `MapSeq`。
fn build_map_begin_ack_arms_encode_(
    fields: &[FieldSchema],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    fields
        .iter()
        .filter(|field| {
            field.presence != Presence::Skipped
                && matches!(
                    field.wire,
                    WireShape::MapLeaf { .. }
                        | WireShape::MapUser { .. }
                        | WireShape::MapNestedSeq { .. }
                )
        })
        .map(|field| {
            let field_index = field.index;
            quote! {
                #field_index => {
                    if matches!(__ack, ::abs_denco::message::EncodeAck::FieldBegin) {
                        self.state_ = #state_ident::MapSeq(#field_index);
                    }
                }
            }
        })
        .collect()
}

/// 自由 map 用户类型 value 子 generator 的 ack 转发。
fn build_map_child_ack_arms_encode_(map_children: &[StructMapChild]) -> Vec<TokenStream2> {
    map_children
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
        .collect()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// `Vec<map>` / `Vec<Option<map>>` 字段（map 作为序列元素）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成 `Vec<map>` 字段外层容器的访问表达式（类型为 `&Vec<...>`）。
fn vec_map_outer_access_(child: &StructVecMapChild) -> TokenStream2 {
    let field_ident = &child.field_ident;
    if child.field_optional {
        quote! {
            match __value.#field_ident.as_ref() {
                ::core::option::Option::Some(__vec) => __vec,
                ::core::option::Option::None => {
                    return ::abs_denco::message::EncodeAction::Done;
                }
            }
        }
    } else {
        quote! { (&__value.#field_ident) }
    }
}

/// 生成取当前元素 map 引用的语句（`let __map = ...;`），元素是 `Option<map>`
/// 时解出 `Some`（`None` 不应到达该状态）。
fn vec_map_elem_map_stmt_(child: &StructVecMapChild, elem_ref: TokenStream2) -> TokenStream2 {
    if child.elem_optional {
        quote! {
            let __elem = #elem_ref;
            let __map = match __elem {
                ::core::option::Option::Some(__map) => __map,
                ::core::option::Option::None => {
                    return ::abs_denco::message::EncodeAction::Done;
                }
            };
        }
    } else {
        quote! {
            let __elem = #elem_ref;
            let __map = __elem;
        }
    }
}

/// 生成 `VecMapElem` 状态分支：写当前元素的 map 头，或（可选元素）写显式
/// null；外层遍历结束写 `WriteSeqEnd`。
fn build_vec_map_elem_arms_(
    vec_map_children: &[StructVecMapChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    vec_map_children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let outer_access = vec_map_outer_access_(child);
            let elem_ref = child
                .container
                .elem_ref_expr_(quote! { __vec }, quote! { __offset });
            let begin = quote! {
                let __len = __map.len();
                self.state_ = #state_ident::VecMapEntry(#field_index, __offset, 0usize);
                return ::abs_denco::message::EncodeAction::WriteMapBegin { count: __len };
            };
            let elem_body = if child.elem_optional {
                quote! {
                    if __offset < __vec.len() {
                        let __elem = #elem_ref;
                        match __elem {
                            ::core::option::Option::Some(__map) => {
                                #begin
                            }
                            ::core::option::Option::None => {
                                self.state_ = #state_ident::VecMapElem(
                                    #field_index,
                                    __offset + 1usize,
                                );
                                return ::abs_denco::message::EncodeAction::WriteValue {
                                    kind: ::abs_denco::message::TokenKind::Unit,
                                    value: ::abs_denco::message::ValueRef::Null,
                                };
                            }
                        }
                    }
                    self.state_ = #state_ident::FieldEnd(#field_index);
                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                }
            } else {
                quote! {
                    if __offset < __vec.len() {
                        let __elem = #elem_ref;
                        let __map = __elem;
                        #begin
                    }
                    self.state_ = #state_ident::FieldEnd(#field_index);
                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                }
            };
            quote! {
                #field_index => {
                    let __vec = #outer_access;
                    #elem_body
                }
            }
        })
        .collect()
}

/// 生成 `VecMapEntry` 状态分支：写当前 entry（leaf value 直接 `WriteEntry`，
/// 用户类型 value 先建子 generator 写 `WriteEntryBegin`），map 结束后回到外层
/// 下一个元素。
fn build_vec_map_entry_arms_(
    vec_map_children: &[StructVecMapChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    let mut arms = Vec::new();
    for child in vec_map_children {
        let field_index = child.field_index;
        let outer_access = vec_map_outer_access_(child);
        let elem_ref = child
            .container
            .elem_ref_expr_(quote! { __vec }, quote! { __offset });
        let map_stmt = vec_map_elem_map_stmt_(child, elem_ref);
        let key_tokens = child.key.token_kind();
        let key_expr = leaf_payload_from_ref_(child.key, quote! { __key });
        let end = quote! {
            self.state_ = #state_ident::VecMapElem(#field_index, __offset + 1usize);
            return ::abs_denco::message::EncodeAction::WriteMapEnd;
        };
        let entry = match child.value {
            crate::schema_::MapElemValue::Leaf(value_kind) => {
                let value_tokens = value_kind.token_kind();
                let value_expr = if value_kind == LeafKind::Unit {
                    quote! { ::abs_denco::message::ValueRef::Null }
                } else {
                    leaf_payload_from_ref_(value_kind, quote! { __entry_value })
                };
                quote! {
                    self.state_ = #state_ident::VecMapEntry(
                        #field_index,
                        __offset,
                        __entry + 1usize,
                    );
                    return ::abs_denco::message::EncodeAction::WriteEntry {
                        key_kind: #key_tokens,
                        key: #key_expr,
                        value_kind: #value_tokens,
                        value: #value_expr,
                    };
                }
            }
            crate::schema_::MapElemValue::User => {
                let Some(user) = &child.user else {
                    continue;
                };
                let slot = &user.slot_ident;
                let factory_slot = &user.factory_slot;
                quote! {
                    self.#slot = ::core::option::Option::Some(
                        (self.#factory_slot)(__entry_value, &self.config_),
                    );
                    self.state_ =
                        #state_ident::VecMapChild(#field_index, __offset, __entry);
                    return ::abs_denco::message::EncodeAction::WriteEntryBegin {
                        kind: #key_tokens,
                        value: #key_expr,
                    };
                }
            }
        };
        arms.push(quote! {
            #field_index => {
                let __vec = #outer_access;
                #map_stmt
                let __len = __map.len();
                if __entry >= __len {
                    #end
                }
                let Some((__key, __entry_value)) = __map.iter().nth(__entry) else {
                    #end
                };
                #entry
            }
        });
    }
    arms
}

/// 生成 `VecMapChild` 状态分支：推进用户类型 value 子 generator，Done 后写
/// `WriteEntryEnd` 并回到 entry 循环。
fn build_vec_map_child_arms_(
    vec_map_children: &[StructVecMapChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref().map(|user| (child, user)))
        .map(|(child, user)| {
            let field_index = child.field_index;
            let slot = &user.slot_ident;
            quote! {
                #field_index => {
                    let __action = match self.#slot.as_mut() {
                        ::core::option::Option::Some(__child) => __child.next(),
                        ::core::option::Option::None => {
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    };
                    if matches!(
                        __action,
                        ::abs_denco::message::EncodeAction::Done
                    ) {
                        let _ = self.#slot.take();
                        self.state_ = #state_ident::VecMapEntry(
                            #field_index,
                            __offset,
                            __entry + 1usize,
                        );
                        return ::abs_denco::message::EncodeAction::WriteEntryEnd;
                    }
                    return __action;
                }
            }
        })
        .collect()
}

/// 生成 `VecMapChild` 状态的 ack 转发臂。
fn build_vec_map_child_ack_arms_(vec_map_children: &[StructVecMapChild]) -> Vec<TokenStream2> {
    vec_map_children
        .iter()
        .filter_map(|child| child.user.as_ref().map(|user| (child, user)))
        .map(|(child, user)| {
            let field_index = child.field_index;
            let slot = &user.slot_ident;
            quote! {
                #field_index => {
                    if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                        __child.ack(__ack);
                    }
                }
            }
        })
        .collect()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 嵌套内联序列与 map 内联序列
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 外层容器引用表达式（嵌套内联序列字段；`None` 只可能出现在不可达路径）。
fn nested_outer_access_expr_(child: &StructNestedChild) -> TokenStream2 {
    let field_ident = &child.field_ident;
    if child.field_optional {
        quote! {
            match __value.#field_ident.as_ref() {
                ::core::option::Option::Some(__outer) => __outer,
                ::core::option::Option::None => {
                    return ::abs_denco::message::EncodeAction::Done;
                }
            }
        }
    } else {
        quote! { (&__value.#field_ident) }
    }
}

/// 外层元素解引用表达式：`Option<Vec<T>>` 外层元素解成 `&Vec<T>`。
///
/// 只用于已确定「当前外层元素是 `Some`」的状态；不可达的 `None` 防御性返回
/// `Done`。
fn nested_unwrap_elem_expr_(child: &StructNestedChild, elem: TokenStream2) -> TokenStream2 {
    if child.elem_optional {
        quote! {
            match #elem {
                ::core::option::Option::Some(__inner) => __inner,
                ::core::option::Option::None => {
                    return ::abs_denco::message::EncodeAction::Done;
                }
            }
        }
    } else {
        elem
    }
}

/// 生成 `NestedOuterStart` 状态：写出一个内层序列头，或写外层序列尾。
fn build_nested_outer_start_arms_(
    children: &[StructNestedChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let outer_access = nested_outer_access_expr_(child);
            let outer_elem_ref = child
                .container
                .elem_ref_expr_(quote! { __outer }, quote! { __offset });
            let elem_begin = if child.elem_optional {
                quote! {
                    let __elem = #outer_elem_ref;
                    let __inner = match __elem {
                        ::core::option::Option::Some(__inner) => __inner,
                        ::core::option::Option::None => {
                            self.state_ = #state_ident::NestedOuterStart(
                                #field_index,
                                __offset + 1usize,
                            );
                            return ::abs_denco::message::EncodeAction::WriteValue {
                                kind: ::abs_denco::message::TokenKind::Unit,
                                value: ::abs_denco::message::ValueRef::Null,
                            };
                        }
                    };
                    self.state_ =
                        #state_ident::NestedInnerElem(#field_index, __offset, 0usize);
                    return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                        count: __inner.len(),
                    };
                }
            } else {
                quote! {
                    let __inner = #outer_elem_ref;
                    self.state_ =
                        #state_ident::NestedInnerElem(#field_index, __offset, 0usize);
                    return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                        count: __inner.len(),
                    };
                }
            };
            quote! {
                #field_index => {
                    let __outer = #outer_access;
                    if __offset < __outer.len() {
                        #elem_begin
                    }
                    self.state_ = #state_ident::FieldEnd(#field_index);
                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                }
            }
        })
        .collect()
}

/// 生成 `NestedInnerElem` 状态：写内层元素（leaf 直接写值，用户类型委托子
/// generator），内层写尽后回到 `NestedOuterStart` 并写内层序列尾。
fn build_nested_inner_elem_arms_(
    children: &[StructNestedChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let outer_access = nested_outer_access_expr_(child);
            let outer_elem_ref = child
                .container
                .elem_ref_expr_(quote! { __outer }, quote! { __offset });
            let outer_elem_expr = nested_unwrap_elem_expr_(child, outer_elem_ref);
            let inner_elem_ref = child
                .inner_container
                .elem_ref_expr_(quote! { __inner }, quote! { __inner_offset });
            let inner_elem_optional = child.inner_elem_optional;
            let element_action = match child.inner {
                crate::schema_::NestedInnerElem::Leaf(kind) => {
                    let kind_tokens = kind.token_kind();
                    let value_expr = if kind == LeafKind::Unit {
                        quote! { ::abs_denco::message::ValueRef::Null }
                    } else if inner_elem_optional {
                        let payload_expr = leaf_payload_from_ref_(kind, quote! { __payload });
                        quote! {
                            match __elem {
                                ::core::option::Option::Some(__payload) => #payload_expr,
                                ::core::option::Option::None => {
                                    ::abs_denco::message::ValueRef::Null
                                }
                            }
                        }
                    } else {
                        leaf_payload_from_ref_(kind, quote! { __elem })
                    };
                    quote! {
                        let __elem = #inner_elem_ref;
                        self.state_ = #state_ident::NestedInnerElem(
                            #field_index,
                            __offset,
                            __inner_offset + 1usize,
                        );
                        return ::abs_denco::message::EncodeAction::WriteValue {
                            kind: #kind_tokens,
                            value: #value_expr,
                        };
                    }
                }
                crate::schema_::NestedInnerElem::User => {
                    let user = child
                        .user
                        .as_ref()
                        .expect("用户类型内层必须有子 generator 槽");
                    let slot = &user.slot_ident;
                    let factory_slot = &user.factory_slot;
                    if inner_elem_optional {
                        quote! {
                            let __elem = #inner_elem_ref;
                            let __inner_value = match __elem {
                                ::core::option::Option::Some(__inner_value) => __inner_value,
                                ::core::option::Option::None => {
                                    self.state_ = #state_ident::NestedInnerElem(
                                        #field_index,
                                        __offset,
                                        __inner_offset + 1usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteValue {
                                        kind: ::abs_denco::message::TokenKind::Unit,
                                        value: ::abs_denco::message::ValueRef::Null,
                                    };
                                }
                            };
                            self.#slot = ::core::option::Option::Some(
                                (self.#factory_slot)(__inner_value, &self.config_),
                            );
                            self.state_ = #state_ident::NestedInnerChild(
                                #field_index,
                                __offset,
                                __inner_offset,
                            );
                            continue;
                        }
                    } else {
                        quote! {
                            let __elem = #inner_elem_ref;
                            self.#slot = ::core::option::Option::Some(
                                (self.#factory_slot)(__elem, &self.config_),
                            );
                            self.state_ = #state_ident::NestedInnerChild(
                                #field_index,
                                __offset,
                                __inner_offset,
                            );
                            continue;
                        }
                    }
                }
            };
            quote! {
                #field_index => {
                    let __outer = #outer_access;
                    if __offset < __outer.len() {
                        let __inner = #outer_elem_expr;
                        if __inner_offset < __inner.len() {
                            #element_action
                        }
                        self.state_ =
                            #state_ident::NestedOuterStart(#field_index, __offset + 1usize);
                        return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                    }
                    self.state_ = #state_ident::FieldEnd(#field_index);
                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                }
            }
        })
        .collect()
}

/// 生成 `NestedInnerChild` 状态：推进内层用户类型子 generator。
fn build_nested_inner_child_arms_(
    children: &[StructNestedChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .filter_map(|child| {
            let user = child.user.as_ref()?;
            let field_index = child.field_index;
            let slot = &user.slot_ident;
            Some(quote! {
                #field_index => {
                    let __action = match self.#slot.as_mut() {
                        ::core::option::Option::Some(__child) => __child.next(),
                        ::core::option::Option::None => {
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    };
                    if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                        let _ = self.#slot.take();
                        self.state_ = #state_ident::NestedInnerElem(
                            #field_index,
                            __offset,
                            __inner_offset + 1usize,
                        );
                        continue;
                    }
                    return __action;
                }
            })
        })
        .collect()
}

/// 生成 `NestedInnerChild` 的 ack 转发（把动作完成回报交给内层子 generator）。
fn build_nested_inner_child_ack_arms_(children: &[StructNestedChild]) -> Vec<TokenStream2> {
    children
        .iter()
        .filter_map(|child| {
            let user = child.user.as_ref()?;
            let field_index = child.field_index;
            let slot = &user.slot_ident;
            Some(quote! {
                #field_index => {
                    if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                        __child.ack(__ack);
                    }
                }
            })
        })
        .collect()
}

/// 生成 `MapNestedEntry` 状态：写当前 entry 的 key（value 随后是内层序列）。
fn build_map_nested_entry_arms_(
    children: &[StructMapNestedChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let field_ident = &child.field_ident;
            let key_tokens = child.key.token_kind();
            let key_expr = leaf_payload_from_ref_(child.key, quote! { __key });
            let map_ref = map_ref_expr_(child.field_optional, field_ident);
            quote! {
                #field_index => {
                    let __map = #map_ref;
                    if __entry >= __map.len() {
                        self.state_ = #state_ident::MapEnd(#field_index);
                        continue;
                    }
                    let Some((__key, _)) = __map.iter().nth(__entry) else {
                        self.state_ = #state_ident::MapEnd(#field_index);
                        continue;
                    };
                    self.state_ = #state_ident::MapNestedValue(#field_index, __entry);
                    return ::abs_denco::message::EncodeAction::WriteEntryBegin {
                        kind: #key_tokens,
                        value: #key_expr,
                    };
                }
            }
        })
        .collect()
}

/// 生成 `MapNestedValue` 状态：写 entry value 的内层序列头。
fn build_map_nested_value_arms_(
    children: &[StructMapNestedChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let field_ident = &child.field_ident;
            let map_ref = map_ref_expr_(child.field_optional, field_ident);
            quote! {
                #field_index => {
                    let __map = #map_ref;
                    let Some((_, __inner)) = __map.iter().nth(__entry) else {
                        self.state_ = #state_ident::MapEnd(#field_index);
                        continue;
                    };
                    self.state_ =
                        #state_ident::MapNestedElem(#field_index, __entry, 0usize);
                    return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                        count: __inner.len(),
                    };
                }
            }
        })
        .collect()
}

/// 生成 `MapNestedElem` 状态：写内层元素，写尽后进入 `MapNestedAfterInner`。
fn build_map_nested_elem_arms_(
    children: &[StructMapNestedChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            let field_ident = &child.field_ident;
            let inner_elem_ref = child
                .inner_container
                .elem_ref_expr_(quote! { __inner }, quote! { __inner_offset });
            let inner_elem_optional = child.inner_elem_optional;
            let element_action = match child.inner {
                crate::schema_::NestedInnerElem::Leaf(kind) => {
                    let kind_tokens = kind.token_kind();
                    let value_expr = if kind == LeafKind::Unit {
                        quote! { ::abs_denco::message::ValueRef::Null }
                    } else if inner_elem_optional {
                        let payload_expr = leaf_payload_from_ref_(kind, quote! { __payload });
                        quote! {
                            match __elem {
                                ::core::option::Option::Some(__payload) => #payload_expr,
                                ::core::option::Option::None => {
                                    ::abs_denco::message::ValueRef::Null
                                }
                            }
                        }
                    } else {
                        leaf_payload_from_ref_(kind, quote! { __elem })
                    };
                    quote! {
                        let __elem = #inner_elem_ref;
                        self.state_ = #state_ident::MapNestedElem(
                            #field_index,
                            __entry,
                            __inner_offset + 1usize,
                        );
                        return ::abs_denco::message::EncodeAction::WriteValue {
                            kind: #kind_tokens,
                            value: #value_expr,
                        };
                    }
                }
                crate::schema_::NestedInnerElem::User => {
                    let user = child
                        .user
                        .as_ref()
                        .expect("用户类型内层必须有子 generator 槽");
                    let slot = &user.slot_ident;
                    let factory_slot = &user.factory_slot;
                    if inner_elem_optional {
                        quote! {
                            let __elem = #inner_elem_ref;
                            let __inner_value = match __elem {
                                ::core::option::Option::Some(__inner_value) => __inner_value,
                                ::core::option::Option::None => {
                                    self.state_ = #state_ident::MapNestedElem(
                                        #field_index,
                                        __entry,
                                        __inner_offset + 1usize,
                                    );
                                    return ::abs_denco::message::EncodeAction::WriteValue {
                                        kind: ::abs_denco::message::TokenKind::Unit,
                                        value: ::abs_denco::message::ValueRef::Null,
                                    };
                                }
                            };
                            self.#slot = ::core::option::Option::Some(
                                (self.#factory_slot)(__inner_value, &self.config_),
                            );
                            self.state_ = #state_ident::MapNestedChild(
                                #field_index,
                                __entry,
                                __inner_offset,
                            );
                            continue;
                        }
                    } else {
                        quote! {
                            let __elem = #inner_elem_ref;
                            self.#slot = ::core::option::Option::Some(
                                (self.#factory_slot)(__elem, &self.config_),
                            );
                            self.state_ = #state_ident::MapNestedChild(
                                #field_index,
                                __entry,
                                __inner_offset,
                            );
                            continue;
                        }
                    }
                }
            };
            let map_ref = map_ref_expr_(child.field_optional, field_ident);
            quote! {
                #field_index => {
                    let __map = #map_ref;
                    let Some((_, __inner)) = __map.iter().nth(__entry) else {
                        self.state_ = #state_ident::MapNestedAfterInner(#field_index, __entry);
                        return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                    };
                    if __inner_offset < __inner.len() {
                        #element_action
                    }
                    self.state_ = #state_ident::MapNestedAfterInner(#field_index, __entry);
                    return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                }
            }
        })
        .collect()
}

/// 生成 `MapNestedChild` 状态：推进 map 内联序列的内层用户类型子 generator。
fn build_map_nested_child_arms_(
    children: &[StructMapNestedChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .filter_map(|child| {
            let user = child.user.as_ref()?;
            let field_index = child.field_index;
            let slot = &user.slot_ident;
            Some(quote! {
                #field_index => {
                    let __action = match self.#slot.as_mut() {
                        ::core::option::Option::Some(__child) => __child.next(),
                        ::core::option::Option::None => {
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    };
                    if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                        let _ = self.#slot.take();
                        self.state_ = #state_ident::MapNestedElem(
                            #field_index,
                            __entry,
                            __inner_offset + 1usize,
                        );
                        continue;
                    }
                    return __action;
                }
            })
        })
        .collect()
}

/// 生成 `MapNestedChild` 的 ack 转发。
fn build_map_nested_child_ack_arms_(children: &[StructMapNestedChild]) -> Vec<TokenStream2> {
    children
        .iter()
        .filter_map(|child| {
            let user = child.user.as_ref()?;
            let field_index = child.field_index;
            let slot = &user.slot_ident;
            Some(quote! {
                #field_index => {
                    if let ::core::option::Option::Some(__child) = self.#slot.as_mut() {
                        __child.ack(__ack);
                    }
                }
            })
        })
        .collect()
}

/// 生成 `MapNestedAfterInner` 状态：内层序列写完后写 `WriteEntryEnd`。
fn build_map_nested_after_inner_arms_(
    children: &[StructMapNestedChild],
    state_ident: &Ident,
) -> Vec<TokenStream2> {
    children
        .iter()
        .map(|child| {
            let field_index = child.field_index;
            quote! {
                #field_index => {
                    self.state_ = #state_ident::MapNestedEntry(
                        #field_index,
                        __entry + 1usize,
                    );
                    return ::abs_denco::message::EncodeAction::WriteEntryEnd;
                }
            }
        })
        .collect()
}
