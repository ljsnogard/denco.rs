//! 可组合容器子机（编码侧）生成器（S2 基础设施，**非公开 API**）。
//!
//! S2 起 `Wire` 树上的容器节点生成一个**私有泛型 generator 类型**
//! （`__DencoEnc_<Type>_<n>`），实现
//! [`TrMessageEncoder<'v>`](::abs_denco::message::TrMessageEncoder)，像现有用户
//! 类型 generator 一样被父机静态组合。形状与 probe（`.tmp/recursive-container-probe`）
//! 的实测结论一一对应：
//!
//! - **叶子 generator**：持有 `&'v 声明类型`，`next()` 产出一次 `WriteValue`
//!   后 `Done`；payload 表达式复用既有 `leaf_payload_from_ref_`；
//! - **序列 generator**：`Start → WriteSeqBegin{count: data.len()}`；
//!   `Next` 创建元素子 generator；`Child` 转发子机动作；`Done` 拦截后推进
//!   `offset_`；所有元素结束写 `WriteSeqEnd`。`count` 恒为 `len()`（编码侧已知
//!   长度）；
//! - **`ack` 路由**：只有 `Child` 状态的 ack 转发给子 generator，自己的
//!   begin/end 动作 ack 由本机消费（用显式状态判断，不猜动作类型）；
//! - **元素位置 `Option`**：`None` 写 `WriteValue{Unit, Null}` 后推进 offset，
//!   `Some(elem)` 创建子 generator；
//! - **用户类型元素**：不生成新 generator，复用父 parser 的 `__C{k}` / `__F{k}`
//!   泛型（工厂 `Fn(&'v E, &MessageConfig) -> C + Copy`）。
//!
//! # 接线
//!
//! S3 起所有容器形态都经本模块生成机器（批次开关已删除），由 `encode_.rs`
//! 调用 [`emit_enc_machines_`]，用 [`EncMachineTokens`] 的四部分接线：类型
//! tokens、构造表达式、注入父 generator 的泛型、定义 tokens。
#![allow(dead_code)]

use zyn::{
    proc_macro2::{Ident, TokenStream as TokenStream2},
    quote::{format_ident, quote},
    syn::{Error, Result, Type},
};

use crate::{
    encode_::leaf_payload_from_ref_,
    schema_::{
        self, AllocContext, AllocatorKind, LeafKind, MapContainerKind, SeqContainerKind,
        strip_option_ty_,
    },
    wire_::{Node, Wire},
};

/// 编码子机生成上下文（由 `encode_.rs` 在 expand 阶段构造）。
pub(crate) struct EncMachineCtx<'a> {
    /// 生成物所属用户类型的 ident（机器命名 `__DencoEnc_<Type>_<n>`）。
    pub(crate) owner_ident_: &'a Ident,
    /// 父类型声明的 tag 宽度 tokens（容器 generator 没有字段 key；只用于满足
    /// `TrMessageEncoder::TAG_WIDTH` 常量）。
    pub(crate) tag_width_: TokenStream2,
    /// 声明类型解析上下文（收集机器需要声明的 allocator 参数泛型，例如
    /// `Vec<u64, A>` 的 `A`：generator 的 `data_: &'v Vec<u64, A>` 引用它）。
    pub(crate) alloc_ctx_: &'a AllocContext,
    /// 用户类型元素 generator 复用父 generator 既有泛型的 ident 对
    /// （`__GV{n}` / `__GVF{n}`）。批次 2 起使用；`None` 时机器按自身遍历序号
    /// 生成 `__EC{n}` / `__EF{n}`。
    pub(crate) user_pair_names_: Option<(&'a Ident, &'a Ident)>,
}

/// 构造子 generator 时的实参表达式（CP2 由父 parser 上下文填写）。
pub(crate) struct EncMachineCtorArgs {
    /// 数据引用表达式（`&'v self.field` / `&'v __vec` 等）。
    pub(crate) data_: TokenStream2,
    /// `MessageConfig` 值（父机 `self.config_.clone()`）。
    pub(crate) config_: TokenStream2,
    /// 用户类型元素工厂值；无用户元素时传 `()`。
    pub(crate) factory_: TokenStream2,
}

/// 一个相对独立的编码子机生成结果。
pub(crate) struct EncMachineTokens {
    /// generator 定义 tokens（先子后父）。
    definitions_: Vec<TokenStream2>,
    /// generator 类型 ident（`__DencoEnc_<Type>_<n>`）。
    ident_: Ident,
    /// generator 泛型实参（与 `generics_` 同序，含 `'v`）。
    args_: Vec<TokenStream2>,
    /// generator 泛型声明（含 `'v`；父级继承时去重）。
    generics_: Vec<TokenStream2>,
    /// 数据引用类型（`&'v 声明类型`），父机槽类型 / 子机构造注解用。
    data_ty_: TokenStream2,
    /// 用户元素工厂类型（`None` 表示无用户元素）。
    factory_ty_: Option<TokenStream2>,
}

impl EncMachineTokens {
    /// generator 类型 tokens（含泛型实参），作为父机槽类型使用。
    pub(crate) fn machine_ty_tokens_(&self) -> TokenStream2 {
        let ident = &self.ident_;
        let args = &self.args_;
        if args.is_empty() {
            quote! { #ident }
        } else {
            quote! { #ident<#(#args),*> }
        }
    }

    /// generator 构造表达式模板（用 [`EncMachineCtorArgs`] 的 3 个表达式填充）。
    pub(crate) fn machine_ctor_expr_(&self, args: &EncMachineCtorArgs) -> TokenStream2 {
        self.ctor_call_(&args.data_, &args.config_, &args.factory_)
    }

    /// 必须注入父 generator `impl<...>` 的泛型声明（不含 `'v`：父级已有）。
    pub(crate) fn machine_generics_(&self) -> Vec<TokenStream2> {
        self.generics_
            .iter()
            .filter(|generic| !generic.to_string().trim_start().starts_with('\''))
            .cloned()
            .collect()
    }

    /// generator 定义 tokens（先子后父）。
    pub(crate) fn definitions_(&self) -> &[TokenStream2] {
        &self.definitions_
    }

    /// 数据引用类型（`&'v 声明类型`）。
    pub(crate) fn data_ty_(&self) -> &TokenStream2 {
        &self.data_ty_
    }

    /// 用户元素工厂类型（无用户元素时为 `()`）。
    pub(crate) fn factory_ty_(&self) -> TokenStream2 {
        self.factory_ty_.clone().unwrap_or_else(|| quote! { () })
    }

    /// 本机是否需要工厂实参。
    pub(crate) fn needs_factory_(&self) -> bool {
        self.factory_ty_.is_some()
    }

    /// 构造本机的表达式：`__DencoEnc_<T>_<n>::new_(data, config, factory)`。
    fn ctor_call_(
        &self,
        data_: &TokenStream2,
        config_: &TokenStream2,
        factory_: &TokenStream2,
    ) -> TokenStream2 {
        let ident = &self.ident_;
        let generic_args = &self.args_;
        if generic_args.is_empty() {
            quote! { #ident::new_(#data_, #config_, #factory_) }
        } else {
            quote! {
                #ident::<#(#generic_args),*>::new_(#data_, #config_, #factory_)
            }
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 入口
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 为一个 `Wire` 节点（及其子树）生成编码 generator 定义。
///
/// `decl_ty` 是该节点在用户类型声明里的类型（可带外层 `Option`）；`ordinal`
/// 是先序遍历游标，保证同一 derive 内命名唯一。
///
/// # Errors
///
/// 覆盖 `Leaf` / owned `Bytes` / `Seq` / `Set` / 借用切片 `Slice` 及其递归组合；
/// 借用叶子与 map、数组、owned 切片、包装、enum payload 在对应批次接入前返回
/// 错误（调用方保证只在对应 flag 打开时调用）。
pub(crate) fn emit_enc_machines_(
    node: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &EncMachineCtx<'_>,
) -> Result<EncMachineTokens> {
    let decl_ty = strip_option_ty_(decl_ty).clone();
    match &node.wire_ {
        Wire::Leaf(kind) => emit_enc_leaf_machine_(*kind, node, &decl_ty, ordinal, ctx),
        // owned `Vec<u8>` 叶子与借用 `&'l [u8]` / `&'l mut [u8]` 叶子的编码
        // 载荷都直接借出字节（`AsRef<[u8]>`），复用同一个叶子 generator。
        Wire::Bytes { mutable: _ } => {
            emit_enc_leaf_machine_(LeafKind::Bytes, node, &decl_ty, ordinal, ctx)
        }
        // 借用 `&'l str`：编码载荷直接借出字符串（`AsRef<str>`）。
        Wire::Str => emit_enc_leaf_machine_(LeafKind::String, node, &decl_ty, ordinal, ctx),
        Wire::Seq { container, elem }
        | Wire::Set {
            container, elem, ..
        } => emit_enc_seq_machine_(*container, node, elem, &decl_ty, ordinal, ctx),
        Wire::Slice { mutable, elem } => {
            emit_enc_slice_machine_(*mutable, node, elem, &decl_ty, ordinal, ctx)
        }
        Wire::Map {
            container,
            key,
            value,
            ..
        } => emit_enc_map_machine_(*container, node, key, value, &decl_ty, ordinal, ctx),
        // batch 6：定长数组 / owned 切片统一按 `&'v [E]` 数据源写出。
        Wire::Array { elem, .. } | Wire::OwnedSlice { elem, .. } => {
            emit_enc_slice_like_machine_(node, elem, &decl_ty, ordinal, ctx)
        }
        // batch 6：单值包装在 wire 上就是内部值本身。
        Wire::Wrapper { inner, .. } => {
            emit_enc_wrapper_machine_(node, inner, &decl_ty, ordinal, ctx)
        }
        Wire::User => Err(Error::new_spanned(
            &decl_ty,
            "编码子机（S2 CP1）暂未覆盖裸用户类型节点（由父 generator 的用户子机处理）",
        )),
        Wire::Delegate => Err(Error::new_spanned(
            &decl_ty,
            "内部错误：泛型委托字段由父 generator 直接转发子机，不应进入容器子机",
        )),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 叶子 generator
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成叶子 generator（标量 / `()` / `String<A>` / owned `Vec<u8, A>`）。
fn emit_enc_leaf_machine_(
    kind: LeafKind,
    node: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &EncMachineCtx<'_>,
) -> Result<EncMachineTokens> {
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = enc_machine_name_(ctx, ordinal_value, "");
    let out_ty = decl_ty;
    let allocator_decls =
        allocator_generic_decls_(&collect_allocator_params_(node, decl_ty, ctx), ctx);
    let mut generics: Vec<TokenStream2> = vec![quote! { 'v }];
    for lifetime in lifetimes_of_ty_(out_ty) {
        generics.push(lifetime);
    }
    for decl in allocator_decls {
        generics.push(decl);
    }
    let args: Vec<TokenStream2> = generic_args_(&generics);
    let tag_width = &ctx.tag_width_;
    let token_kind = kind.token_kind();
    let payload = leaf_payload_from_ref_(kind, quote! { self.value_ });
    let definition = quote! {
        /// denco 内部：叶子编码 generator（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*>
        where
            #out_ty: 'v,
        {
            value_: &'v #out_ty,
            sent_: bool,
        }

        impl<#(#generics),*> #name<#(#args),*>
        where
            #out_ty: 'v,
        {
            /// 构造叶子 generator。
            fn new_(
                value: &'v #out_ty,
                config: ::abs_denco::message::MessageConfig,
                _factory: (),
            ) -> Self {
                let _ = config;
                Self {
                    value_: value,
                    sent_: false,
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageEncoder<'v> for #name<#(#args),*>
        where
            #out_ty: 'v,
        {
            type Value = #out_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                if self.sent_ {
                    return ::abs_denco::message::EncodeAction::Done;
                }
                self.sent_ = true;
                ::abs_denco::message::EncodeAction::WriteValue {
                    kind: #token_kind,
                    value: #payload,
                }
            }

            fn ack(&mut self, _ack: ::abs_denco::message::EncodeAck) {}
        }
    };
    Ok(EncMachineTokens {
        definitions_: vec![definition],
        ident_: name,
        args_: args,
        generics_: generics,
        data_ty_: quote! { &'v #out_ty },
        factory_ty_: None,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 序列 / 集合容器 generator
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成序列 / 集合容器 generator（元素是叶子 generator 或用户类型 generator）。
fn emit_enc_seq_machine_(
    container: SeqContainerKind,
    node: &Node,
    elem: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &EncMachineCtx<'_>,
) -> Result<EncMachineTokens> {
    let elem_decl_ty = schema_::sequence_elem_decl_ty_(decl_ty);
    let elem_optional = elem.site_.optional_;
    if container.is_set_() && elem_optional {
        return Err(Error::new_spanned(
            decl_ty,
            "集合容器的元素位置不接受显式 null（schema 本应已拒绝）",
        ));
    }
    let mut definitions: Vec<TokenStream2> = Vec::new();
    let mut generics: Vec<TokenStream2> = vec![quote! { 'v }];
    for lifetime in extra_lifetimes_(&elem_decl_ty, decl_ty) {
        generics.push(lifetime);
    }
    for decl in allocator_generic_decls_(&collect_allocator_params_(node, decl_ty, ctx), ctx) {
        generics.push(decl);
    }
    struct ChildPlan {
        ty_: TokenStream2,
        factory_ty_: Option<TokenStream2>,
        ctor_: TokenStream2,
        user_: bool,
    }
    let child = if matches!(elem.wire_, Wire::User) {
        let pair_ordinal = *ordinal;
        *ordinal += 1usize;
        let (child_ident, factory_ident) = match ctx.user_pair_names_ {
            Some((child_ident, factory_ident)) => (child_ident.clone(), factory_ident.clone()),
            None => (
                format_ident!("__EC{}", pair_ordinal),
                format_ident!("__EF{}", pair_ordinal),
            ),
        };
        generics.push(quote! {
            #child_ident: ::abs_denco::message::TrMessageEncoder<'v>
        });
        generics.push(quote! {
            #factory_ident: ::core::ops::Fn(
                &'v #elem_decl_ty,
                &::abs_denco::message::MessageConfig,
            ) -> #child_ident
                + ::core::marker::Copy
        });
        ChildPlan {
            ty_: quote! { #child_ident },
            factory_ty_: Some(quote! { #factory_ident }),
            ctor_: quote! {},
            user_: true,
        }
    } else {
        let child = emit_enc_machines_(elem, &elem_decl_ty, ordinal, ctx)?;
        definitions.extend(child.definitions_.iter().cloned());
        for decl in child.generics_.iter() {
            generics.push(decl.clone());
        }
        let child_ty = child.machine_ty_tokens_();
        let factory_expr = if child.needs_factory_() {
            quote! { self.__factory_ }
        } else {
            quote! { () }
        };
        let ctor = child.ctor_call_(
            &quote! { __elem_ref },
            &quote! { self.config_.clone() },
            &factory_expr,
        );
        ChildPlan {
            ty_: child_ty,
            factory_ty_: child.factory_ty_.clone(),
            ctor_: ctor,
            user_: false,
        }
    };
    let child_ty_local = child.ty_.clone();
    let child_factory_ty = child.factory_ty_.clone();
    let child_is_user = child.user_;
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    let data_ty = quote! { &'v #decl_ty };
    let state_name = enc_state_name_(ctx, *ordinal);
    let elem_ref = container.elem_ref_expr_(quote! { __data }, quote! { __offset });
    // 子 generator 在父机内的构造表达式（`__elem_ref` 是 `&'v 元素类型`）。
    let child_create = if child_is_user {
        quote! { (self.__factory_)(__elem_ref, &self.config_) }
    } else {
        child.ctor_.clone()
    };
    let next_advance = if elem_optional {
        quote! {
            let __elem = #elem_ref;
            match __elem {
                ::core::option::Option::Some(__inner) => {
                    let __elem_ref = __inner;
                    let __child = #child_create;
                    self.state_ = #state_name::Child(__child);
                }
                ::core::option::Option::None => {
                    self.offset_ += 1usize;
                    self.state_ = #state_name::Next;
                    return ::abs_denco::message::EncodeAction::WriteValue {
                        kind: ::abs_denco::message::TokenKind::Unit,
                        value: ::abs_denco::message::EncodeValue::Null,
                    };
                }
            }
        }
    } else {
        quote! {
            let __elem_ref = #elem_ref;
            let __child = #child_create;
            self.state_ = #state_name::Child(__child);
        }
    };
    let factory_field = child_factory_ty
        .as_ref()
        .map(|ty| quote! { __factory_: #ty, });
    let factory_param = match &child_factory_ty {
        Some(ty) => quote! { factory: #ty, },
        None => quote! { _factory: (), },
    };
    let factory_init = child_factory_ty
        .as_ref()
        .map(|_| quote! { __factory_: factory, });
    // BTreeSet 的 allocator 实参出现在 `decl_ty` 里（`&'v BTreeSet<T,A>`），
    // 其 WF 要求 `A: AllocatorClone`（与 BTreeMap 一致）。HashSet 的 allocator
    // 只要求 `Allocator`（已由 allocator_generic_decls_ 收集）。
    let allocator_where = if container == SeqContainerKind::BTreeSet {
        match &node.site_.alloc_ {
            AllocatorKind::Param { ident, .. } => {
                quote! { , #ident: ::core::alloc::AllocatorClone }
            }
            AllocatorKind::Concrete(ty) => {
                quote! { , #ty: ::core::alloc::AllocatorClone }
            }
            AllocatorKind::None => quote! {},
        }
    } else {
        quote! {}
    };
    let tag_width = &ctx.tag_width_;
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = enc_machine_name_(ctx, ordinal_value, "");
    let definition = quote! {
        /// denco 内部：序列 / 集合编码 generator 的状态机状态。
        #[allow(non_camel_case_types)]
        enum #state_name<__DencoEncChild> {
            /// 尚未发 `WriteSeqBegin`。
            Start,
            /// 该写下一个元素（偏移在 `offset_`）。
            Next,
            /// 当前元素子 generator 已激活。
            Child(__DencoEncChild),
            /// 已发 `WriteSeqEnd`，等待 ack 后收尾。
            End,
        }

        /// denco 内部：序列 / 集合编码 generator（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*>
        where
            #decl_ty: 'v
            #allocator_where,
        {
            data_: #data_ty,
            config_: ::abs_denco::message::MessageConfig,
            #factory_field
            state_: #state_name<#child_ty_local>,
            offset_: usize,
            done_: bool,
        }

        impl<#(#generics),*> #name<#(#args),*>
        where
            #decl_ty: 'v
            #allocator_where,
        {
            /// 构造序列容器 generator。
            fn new_(
                data: #data_ty,
                config: ::abs_denco::message::MessageConfig,
                #factory_param
            ) -> Self {
                Self {
                    data_: data,
                    config_: config,
                    #factory_init
                    state_: #state_name::Start,
                    offset_: 0usize,
                    done_: false,
                }
            }

            /// 取当前激活元素子 generator 的可变引用。
            fn __denco_child_mut_(
                &mut self,
            ) -> ::core::option::Option<&mut #child_ty_local> {
                match &mut self.state_ {
                    #state_name::Child(__child) => ::core::option::Option::Some(__child),
                    _ => ::core::option::Option::None,
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageEncoder<'v> for #name<#(#args),*>
        where
            #decl_ty: 'v
            #allocator_where,
        {
            type Value = #decl_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                loop {
                    match &mut self.state_ {
                        #state_name::Start => {
                            self.state_ = #state_name::Next;
                            let __data: #data_ty = self.data_;
                            return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                count: __data.len(),
                            };
                        }
                        #state_name::Next => {
                            let __offset = self.offset_;
                            let __data: #data_ty = self.data_;
                            if __offset >= __data.len() {
                                self.state_ = #state_name::End;
                                return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                            }
                            #next_advance
                        }
                        #state_name::Child(_) => {
                            let __action = match self.__denco_child_mut_() {
                                ::core::option::Option::Some(__child) => {
                                    ::abs_denco::message::TrMessageEncoder::next(__child)
                                }
                                ::core::option::Option::None => {
                                    self.done_ = true;
                                    return ::abs_denco::message::EncodeAction::Done;
                                }
                            };
                            if !matches!(
                                __action,
                                ::abs_denco::message::EncodeAction::Done
                            ) {
                                return __action;
                            }
                            self.offset_ += 1usize;
                            self.state_ = #state_name::Next;
                        }
                        #state_name::End => {
                            self.done_ = true;
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    }
                }
            }

            fn ack(&mut self, ack: ::abs_denco::message::EncodeAck) {
                match &mut self.state_ {
                    #state_name::Child(__child) => {
                        ::abs_denco::message::TrMessageEncoder::ack(__child, ack)
                    }
                    _ => {}
                }
            }
        }
    };
    definitions.push(definition);
    Ok(EncMachineTokens {
        definitions_: definitions,
        ident_: name,
        args_: args,
        generics_: generics,
        data_ty_: data_ty,
        factory_ty_: child_factory_ty,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 借用切片 generator（batch 3 `borrowed_slice`）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成借用切片 generator（`&'l [T]` / `&'l mut [T]` / `&'l [Inner]` / ...）。
///
/// 编码侧只是按序列把已有切片写出（`SliceLike` 语义）：`count = len()`，
/// 逐元素 `WriteValue`（leaf 元素）或子 generator（用户类型元素），最后
/// `WriteSeqEnd`；数据源始终是 `&'v &'l [E]`，不产生任何分配。
fn emit_enc_slice_machine_(
    _mutable: bool,
    node: &Node,
    elem: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &EncMachineCtx<'_>,
) -> Result<EncMachineTokens> {
    let elem_decl_ty = schema_::borrowed_slice_elem_ty_(decl_ty);
    let mut definitions: Vec<TokenStream2> = Vec::new();
    let mut generics: Vec<TokenStream2> = vec![quote! { 'v }];
    for lifetime in extra_lifetimes_(decl_ty, &elem_decl_ty) {
        generics.push(lifetime);
    }
    for decl in allocator_generic_decls_(&collect_allocator_params_(node, decl_ty, ctx), ctx) {
        generics.push(decl);
    }
    struct ChildPlan {
        ty_: TokenStream2,
        factory_ty_: Option<TokenStream2>,
        ctor_: TokenStream2,
        user_: bool,
    }
    let child = if matches!(elem.wire_, Wire::User) {
        let pair_ordinal = *ordinal;
        *ordinal += 1usize;
        let (child_ident, factory_ident) = match ctx.user_pair_names_ {
            Some((child_ident, factory_ident)) => (child_ident.clone(), factory_ident.clone()),
            None => (
                format_ident!("__EC{}", pair_ordinal),
                format_ident!("__EF{}", pair_ordinal),
            ),
        };
        generics.push(quote! {
            #child_ident: ::abs_denco::message::TrMessageEncoder<'v>
        });
        generics.push(quote! {
            #factory_ident: ::core::ops::Fn(
                &'v #elem_decl_ty,
                &::abs_denco::message::MessageConfig,
            ) -> #child_ident
                + ::core::marker::Copy
        });
        ChildPlan {
            ty_: quote! { #child_ident },
            factory_ty_: Some(quote! { #factory_ident }),
            ctor_: quote! {},
            user_: true,
        }
    } else {
        let child = emit_enc_machines_(elem, &elem_decl_ty, ordinal, ctx)?;
        definitions.extend(child.definitions_.iter().cloned());
        for decl in child.generics_.iter() {
            generics.push(decl.clone());
        }
        let child_ty = child.machine_ty_tokens_();
        let factory_expr = if child.needs_factory_() {
            quote! { self.__factory_ }
        } else {
            quote! { () }
        };
        let ctor = child.ctor_call_(
            &quote! { __elem_ref },
            &quote! { self.config_.clone() },
            &factory_expr,
        );
        ChildPlan {
            ty_: child_ty,
            factory_ty_: child.factory_ty_.clone(),
            ctor_: ctor,
            user_: false,
        }
    };
    let child_ty_local = child.ty_.clone();
    let child_factory_ty = child.factory_ty_.clone();
    let child_is_user = child.user_;
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    let data_ty = quote! { &'v #decl_ty };
    let state_name = enc_state_name_(ctx, *ordinal);
    let child_create = if child_is_user {
        quote! { (self.__factory_)(__elem_ref, &self.config_) }
    } else {
        child.ctor_.clone()
    };
    let factory_field = child_factory_ty
        .as_ref()
        .map(|ty| quote! { __factory_: #ty, });
    let factory_param = match &child_factory_ty {
        Some(ty) => quote! { factory: #ty, },
        None => quote! { _factory: (), },
    };
    let factory_init = child_factory_ty
        .as_ref()
        .map(|_| quote! { __factory_: factory, });
    let tag_width = &ctx.tag_width_;
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = enc_machine_name_(ctx, ordinal_value, "_Slice");
    let definition = quote! {
        /// denco 内部：借用切片编码 generator 的状态机状态。
        #[allow(non_camel_case_types)]
        enum #state_name<__DencoEncChild> {
            /// 尚未发 `WriteSeqBegin`。
            Start,
            /// 该写下一个元素（偏移在 `offset_`）。
            Next,
            /// 当前元素子 generator 已激活。
            Child(__DencoEncChild),
            /// 已发 `WriteSeqEnd`，等待 ack 后收尾。
            End,
        }

        /// denco 内部：借用切片编码 generator（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*>
        where
            #decl_ty: 'v,
        {
            data_: #data_ty,
            config_: ::abs_denco::message::MessageConfig,
            #factory_field
            state_: #state_name<#child_ty_local>,
            offset_: usize,
            done_: bool,
        }

        impl<#(#generics),*> #name<#(#args),*>
        where
            #decl_ty: 'v,
        {
            /// 构造借用切片 generator。
            fn new_(
                data: #data_ty,
                config: ::abs_denco::message::MessageConfig,
                #factory_param
            ) -> Self {
                Self {
                    data_: data,
                    config_: config,
                    #factory_init
                    state_: #state_name::Start,
                    offset_: 0usize,
                    done_: false,
                }
            }

            /// 取当前激活元素子 generator 的可变引用。
            fn __denco_child_mut_(
                &mut self,
            ) -> ::core::option::Option<&mut #child_ty_local> {
                match &mut self.state_ {
                    #state_name::Child(__child) => ::core::option::Option::Some(__child),
                    _ => ::core::option::Option::None,
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageEncoder<'v> for #name<#(#args),*>
        where
            #decl_ty: 'v,
        {
            type Value = #decl_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                loop {
                    match &mut self.state_ {
                        #state_name::Start => {
                            self.state_ = #state_name::Next;
                            let __data: #data_ty = self.data_;
                            return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                count: __data.len(),
                            };
                        }
                        #state_name::Next => {
                            let __offset = self.offset_;
                            let __data: #data_ty = self.data_;
                            if __offset >= __data.len() {
                                self.state_ = #state_name::End;
                                return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                            }
                            let __elem_ref: &'v #elem_decl_ty = &(*__data)[__offset];
                            let __child = #child_create;
                            self.state_ = #state_name::Child(__child);
                        }
                        #state_name::Child(_) => {
                            let __action = match self.__denco_child_mut_() {
                                ::core::option::Option::Some(__child) => {
                                    ::abs_denco::message::TrMessageEncoder::next(__child)
                                }
                                ::core::option::Option::None => {
                                    self.done_ = true;
                                    return ::abs_denco::message::EncodeAction::Done;
                                }
                            };
                            if !matches!(
                                __action,
                                ::abs_denco::message::EncodeAction::Done
                            ) {
                                return __action;
                            }
                            self.offset_ += 1usize;
                            self.state_ = #state_name::Next;
                        }
                        #state_name::End => {
                            self.done_ = true;
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    }
                }
            }

            fn ack(&mut self, ack: ::abs_denco::message::EncodeAck) {
                match &mut self.state_ {
                    #state_name::Child(__child) => {
                        ::abs_denco::message::TrMessageEncoder::ack(__child, ack)
                    }
                    _ => {}
                }
            }
        }
    };
    definitions.push(definition);
    Ok(EncMachineTokens {
        definitions_: definitions,
        ident_: name,
        args_: args,
        generics_: generics,
        data_ty_: data_ty,
        factory_ty_: child_factory_ty,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 定长数组 / owned 切片 generator（batch 6 `array_wrapper`）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成定长数组 / owned 切片 generator。
///
/// 编码侧两种形态同构（P2 `SliceLike` 语义）：`data_: &'v [E]`，`count` 恒为
/// `data.len()`（数组时即类型级 `N`），逐元素 `WriteValue`（leaf 元素）或转发
/// 子 generator（用户类型元素），最后 `WriteSeqEnd`；不产生任何分配。数据源由
/// 父 generator 用 `&field[..]`（数组）或 `&**field`（owned 切片）借出。
fn emit_enc_slice_like_machine_(
    node: &Node,
    elem: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &EncMachineCtx<'_>,
) -> Result<EncMachineTokens> {
    let elem_decl_ty = match &node.wire_ {
        Wire::Array { .. } => schema_::array_elem_decl_ty_(decl_ty),
        _ => schema_::owned_slice_parts_(decl_ty)
            .map(|(elem_ty, _)| elem_ty)
            .ok_or_else(|| {
                Error::new_spanned(
                    decl_ty,
                    "owned 切片 generator 需要 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>` 声明类型",
                )
            })?,
    };
    let mut definitions: Vec<TokenStream2> = Vec::new();
    let mut generics: Vec<TokenStream2> = vec![quote! { 'v }];
    for lifetime in extra_lifetimes_(decl_ty, &elem_decl_ty) {
        generics.push(lifetime);
    }
    for decl in allocator_generic_decls_(&collect_allocator_params_(elem, &elem_decl_ty, ctx), ctx)
    {
        generics.push(decl);
    }
    struct ChildPlan {
        ty_: TokenStream2,
        factory_ty_: Option<TokenStream2>,
        ctor_: TokenStream2,
        user_: bool,
    }
    let child = if matches!(elem.wire_, Wire::User) {
        let pair_ordinal = *ordinal;
        *ordinal += 1usize;
        let (child_ident, factory_ident) = match ctx.user_pair_names_ {
            Some((child_ident, factory_ident)) => (child_ident.clone(), factory_ident.clone()),
            None => (
                format_ident!("__EC{}", pair_ordinal),
                format_ident!("__EF{}", pair_ordinal),
            ),
        };
        generics.push(quote! {
            #child_ident: ::abs_denco::message::TrMessageEncoder<'v>
        });
        generics.push(quote! {
            #factory_ident: ::core::ops::Fn(
                &'v #elem_decl_ty,
                &::abs_denco::message::MessageConfig,
            ) -> #child_ident
                + ::core::marker::Copy
        });
        ChildPlan {
            ty_: quote! { #child_ident },
            factory_ty_: Some(quote! { #factory_ident }),
            ctor_: quote! {},
            user_: true,
        }
    } else {
        let child = emit_enc_machines_(elem, &elem_decl_ty, ordinal, ctx)?;
        definitions.extend(child.definitions_.iter().cloned());
        for decl in child.generics_.iter() {
            generics.push(decl.clone());
        }
        let child_ty = child.machine_ty_tokens_();
        let factory_expr = if child.needs_factory_() {
            quote! { self.__factory_ }
        } else {
            quote! { () }
        };
        let ctor = child.ctor_call_(
            &quote! { __elem_ref },
            &quote! { self.config_.clone() },
            &factory_expr,
        );
        ChildPlan {
            ty_: child_ty,
            factory_ty_: child.factory_ty_.clone(),
            ctor_: ctor,
            user_: false,
        }
    };
    let child_ty_local = child.ty_.clone();
    let child_factory_ty = child.factory_ty_.clone();
    let child_is_user = child.user_;
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    let data_ty = quote! { &'v [#elem_decl_ty] };
    let state_name = enc_state_name_(ctx, *ordinal);
    let child_create = if child_is_user {
        quote! { (self.__factory_)(__elem_ref, &self.config_) }
    } else {
        child.ctor_.clone()
    };
    let factory_field = child_factory_ty
        .as_ref()
        .map(|ty| quote! { __factory_: #ty, });
    let factory_param = match &child_factory_ty {
        Some(ty) => quote! { factory: #ty, },
        None => quote! { _factory: (), },
    };
    let factory_init = child_factory_ty
        .as_ref()
        .map(|_| quote! { __factory_: factory, });
    let tag_width = &ctx.tag_width_;
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = enc_machine_name_(ctx, ordinal_value, "_SliceLike");
    let definition = quote! {
        /// denco 内部：定长数组 / owned 切片编码 generator 的状态机状态。
        #[allow(non_camel_case_types)]
        enum #state_name<__DencoEncChild> {
            /// 尚未发 `WriteSeqBegin`。
            Start,
            /// 该写下一个元素（偏移在 `offset_`）。
            Next,
            /// 当前元素子 generator 已激活。
            Child(__DencoEncChild),
            /// 已发 `WriteSeqEnd`，等待 ack 后收尾。
            End,
        }

        /// denco 内部：定长数组 / owned 切片编码 generator（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*>
        where
            #elem_decl_ty: 'v,
        {
            data_: #data_ty,
            config_: ::abs_denco::message::MessageConfig,
            #factory_field
            state_: #state_name<#child_ty_local>,
            offset_: usize,
            done_: bool,
        }

        impl<#(#generics),*> #name<#(#args),*>
        where
            #elem_decl_ty: 'v,
        {
            /// 构造定长数组 / owned 切片 generator。
            fn new_(
                data: #data_ty,
                config: ::abs_denco::message::MessageConfig,
                #factory_param
            ) -> Self {
                Self {
                    data_: data,
                    config_: config,
                    #factory_init
                    state_: #state_name::Start,
                    offset_: 0usize,
                    done_: false,
                }
            }

            /// 取当前激活元素子 generator 的可变引用。
            fn __denco_child_mut_(
                &mut self,
            ) -> ::core::option::Option<&mut #child_ty_local> {
                match &mut self.state_ {
                    #state_name::Child(__child) => ::core::option::Option::Some(__child),
                    _ => ::core::option::Option::None,
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageEncoder<'v> for #name<#(#args),*>
        where
            #elem_decl_ty: 'v,
        {
            type Value = [#elem_decl_ty];

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                loop {
                    match &mut self.state_ {
                        #state_name::Start => {
                            self.state_ = #state_name::Next;
                            let __data: #data_ty = self.data_;
                            return ::abs_denco::message::EncodeAction::WriteSeqBegin {
                                count: __data.len(),
                            };
                        }
                        #state_name::Next => {
                            let __offset = self.offset_;
                            let __data: #data_ty = self.data_;
                            if __offset >= __data.len() {
                                self.state_ = #state_name::End;
                                return ::abs_denco::message::EncodeAction::WriteSeqEnd;
                            }
                            let __elem_ref: &'v #elem_decl_ty = &__data[__offset];
                            let __child = #child_create;
                            self.state_ = #state_name::Child(__child);
                        }
                        #state_name::Child(_) => {
                            let __action = match self.__denco_child_mut_() {
                                ::core::option::Option::Some(__child) => {
                                    ::abs_denco::message::TrMessageEncoder::next(__child)
                                }
                                ::core::option::Option::None => {
                                    self.done_ = true;
                                    return ::abs_denco::message::EncodeAction::Done;
                                }
                            };
                            if !matches!(
                                __action,
                                ::abs_denco::message::EncodeAction::Done
                            ) {
                                return __action;
                            }
                            self.offset_ += 1usize;
                            self.state_ = #state_name::Next;
                        }
                        #state_name::End => {
                            self.done_ = true;
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    }
                }
            }

            fn ack(&mut self, ack: ::abs_denco::message::EncodeAck) {
                match &mut self.state_ {
                    #state_name::Child(__child) => {
                        ::abs_denco::message::TrMessageEncoder::ack(__child, ack)
                    }
                    _ => {}
                }
            }
        }
    };
    definitions.push(definition);
    Ok(EncMachineTokens {
        definitions_: definitions,
        ident_: name,
        args_: args,
        generics_: generics,
        data_ty_: data_ty,
        factory_ty_: child_factory_ty,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 单值包装 generator（batch 6：`Box/Rc/Arc<T>`）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成单值包装 generator（`Box<T, A>` / `Rc<T>` / `Arc<T>`）。
///
/// 包装容器在 wire 上就是内部值本身，因此：
/// - 内部是 leaf / 借用 leaf：直接复用内部叶子 generator（数据引用由父机
///   `&**field` 借出，`payload` 经 `AsRef` 取得）；
/// - 内部是用户类型：生成一层**转发 generator**，持有父 generator 既有用户
///   子 generator 槽（`__G{n}`，构造时由父机 `take()` 传入），`next()` / `ack()`
///   原样转发。
fn emit_enc_wrapper_machine_(
    _node: &Node,
    inner: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &EncMachineCtx<'_>,
) -> Result<EncMachineTokens> {
    let inner_decl_ty = schema_::wrapper_inner_ty_(decl_ty);
    if !matches!(inner.wire_, Wire::User) {
        return emit_enc_machines_(inner, &inner_decl_ty, ordinal, ctx);
    }
    let pair_ordinal = *ordinal;
    let child_ident = match ctx.user_pair_names_ {
        Some((child_ident, _factory_ident)) => child_ident.clone(),
        None => format_ident!("__EC{}", pair_ordinal),
    };
    let generics = dedupe_generics_(&[
        quote! { 'v },
        quote! {
            #child_ident: ::abs_denco::message::TrMessageEncoder<'v>
        },
    ]);
    let args = generic_args_(&generics);
    let state_name = enc_state_name_(ctx, *ordinal);
    *ordinal += 1usize;
    let name = enc_machine_name_(ctx, *ordinal, "_Wrapper");
    *ordinal += 1usize;
    let tag_width = &ctx.tag_width_;
    let factory_ty = quote! { ::core::option::Option<#child_ident> };
    let definition = quote! {
        /// denco 内部：单值包装编码 generator（转发父 generator 的用户子 generator）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*> {
            child_: ::core::option::Option<#child_ident>,
            done_: bool,
            /// 占位：让 `'v` 出现在字段类型里（转发 generator 不直接持有数据）。
            marker_: ::core::marker::PhantomData<&'v ()>,
        }

        impl<#(#generics),*> #name<#(#args),*> {
            /// 构造转发 generator；`child` 是父 generator 已构造好的用户子 generator。
            fn new_(
                _data: (),
                config: ::abs_denco::message::MessageConfig,
                child: #factory_ty,
            ) -> Self {
                let _ = config;
                Self {
                    child_: child,
                    done_: false,
                    marker_: ::core::marker::PhantomData,
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageEncoder<'v> for #name<#(#args),*> {
            type Value = #child_ident::Value;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                if self.done_ {
                    return ::abs_denco::message::EncodeAction::Done;
                }
                let __action = match self.child_.as_mut() {
                    ::core::option::Option::Some(__child) => {
                        ::abs_denco::message::TrMessageEncoder::next(__child)
                    }
                    ::core::option::Option::None => {
                        self.done_ = true;
                        return ::abs_denco::message::EncodeAction::Done;
                    }
                };
                if matches!(__action, ::abs_denco::message::EncodeAction::Done) {
                    self.done_ = true;
                }
                __action
            }

            fn ack(&mut self, ack: ::abs_denco::message::EncodeAck) {
                if let ::core::option::Option::Some(__child) = self.child_.as_mut() {
                    ::abs_denco::message::TrMessageEncoder::ack(__child, ack);
                }
            }
        }
    };
    let _ = state_name;
    Ok(EncMachineTokens {
        definitions_: vec![definition],
        ident_: name,
        args_: args,
        generics_: generics,
        data_ty_: quote! { () },
        factory_ty_: Some(factory_ty),
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 自由 map generator（batch 4 公共前置；value 可以是任意子容器）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成自由 map 编码 generator（`BTreeMap<K, V>` / `HashMap<K, V>`）。
///
/// 动作序列与旧扁平路径逐字节一致：`WriteMapBegin{count}` → 每个 entry
/// `WriteEntryBegin{key}` + value 子 generator 动作 + `WriteEntryEnd` →
/// `WriteMapEnd`。value 允许任意子容器（`map value 内联序列` 由子 generator
/// 组合）。
fn emit_enc_map_machine_(
    container: MapContainerKind,
    node: &Node,
    key: &Node,
    value: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &EncMachineCtx<'_>,
) -> Result<EncMachineTokens> {
    // key 形状：内置叶子，或由 `TrMapKey` 声明编码投影的叶子形状用户类型。
    let key_leaf = match &key.wire_ {
        Wire::Leaf(kind) => Some(*kind),
        Wire::User => None,
        _ => {
            return Err(Error::new_spanned(
                decl_ty,
                "自由 map 的 key 必须是叶子或叶子形状用户类型（schema 应已拒绝）",
            ));
        }
    };
    let value_ty = schema_::map_value_ty_(decl_ty);
    let mut definitions: Vec<TokenStream2> = Vec::new();
    let mut generics: Vec<TokenStream2> = vec![quote! { 'v }];
    for lifetime in lifetimes_of_ty_(decl_ty) {
        generics.push(lifetime);
    }
    for decl in allocator_generic_decls_(&collect_allocator_params_(node, decl_ty, ctx), ctx) {
        generics.push(decl);
    }
    // value 子 generator：用户类型（`BTreeMap<K, Inner>`）复用父 generator 泛型；
    // 其它形态（leaf / 内联序列）递归生成具体机器（batch 5）。
    struct ChildPlan {
        ty_: TokenStream2,
        factory_ty_: Option<TokenStream2>,
        ctor_: TokenStream2,
        user_: bool,
    }
    let child = if matches!(value.wire_, Wire::User) {
        let pair_ordinal = *ordinal;
        *ordinal += 1usize;
        let (child_ident, factory_ident) = match ctx.user_pair_names_ {
            Some((child_ident, factory_ident)) => (child_ident.clone(), factory_ident.clone()),
            None => (
                format_ident!("__EC{}", pair_ordinal),
                format_ident!("__EF{}", pair_ordinal),
            ),
        };
        generics.push(quote! {
            #child_ident: ::abs_denco::message::TrMessageEncoder<'v>
        });
        generics.push(quote! {
            #factory_ident: ::core::ops::Fn(
                &'v #value_ty,
                &::abs_denco::message::MessageConfig,
            ) -> #child_ident
                + ::core::marker::Copy
        });
        ChildPlan {
            ty_: quote! { #child_ident },
            factory_ty_: Some(quote! { #factory_ident }),
            ctor_: quote! {},
            user_: true,
        }
    } else {
        let child = emit_enc_machines_(value, &value_ty, ordinal, ctx)?;
        definitions.extend(child.definitions_.iter().cloned());
        for decl in child.generics_.iter() {
            generics.push(decl.clone());
        }
        let child_ty = child.machine_ty_tokens_();
        let factory_expr = if child.needs_factory_() {
            quote! { self.__factory_ }
        } else {
            quote! { () }
        };
        let ctor = child.ctor_call_(
            &quote! { __value },
            &quote! { self.config_.clone() },
            &factory_expr,
        );
        ChildPlan {
            ty_: child_ty,
            factory_ty_: child.factory_ty_.clone(),
            ctor_: ctor,
            user_: false,
        }
    };
    let child_ty = child.ty_.clone();
    let child_factory_ty = child.factory_ty_.clone();
    let child_is_user = child.user_;
    // value 子 generator 在父机 `next()` 内的构造表达式（`__value` 是
    // `&'v value_ty`）。
    let child_create = if child_is_user {
        quote! { (self.__factory_)(__value, &self.config_) }
    } else {
        child.ctor_.clone()
    };
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    let data_ty = quote! { &'v #decl_ty };
    let state_name = enc_state_name_(ctx, *ordinal);
    let key_action = match key_leaf {
        Some(key_kind) => {
            let tokens = key_kind.token_kind();
            let payload = leaf_payload_from_ref_(key_kind, quote! { __key });
            quote! {
                ::abs_denco::message::EncodeAction::WriteEntryBegin {
                    kind: #tokens,
                    value: #payload,
                }
            }
        }
        None => {
            let key_ty = schema_::map_key_ty_(decl_ty);
            quote! {
                {
                    let (__key_kind, __key_value) =
                        <#key_ty as ::abs_denco::message::TrMapKey>::key_ref(__key);
                    ::abs_denco::message::EncodeAction::WriteEntryBeginOneOf {
                        keys: <#key_ty as ::abs_denco::message::TrMapKey>::KINDS,
                        kind: __key_kind,
                        value: __key_value,
                    }
                }
            }
        }
    };
    let factory_field = child_factory_ty
        .as_ref()
        .map(|ty| quote! { __factory_: #ty, });
    let factory_param = match &child_factory_ty {
        Some(ty) => quote! { factory: #ty, },
        None => quote! { _factory: (), },
    };
    let factory_init = child_factory_ty
        .as_ref()
        .map(|_| quote! { __factory_: factory, });
    // BTreeMap 的 allocator 实参会出现在 `decl_ty` 里（`&'v BTreeMap<K,V,A>`），
    // 其 WF 要求 `A: AllocatorClone`；encode 侧不构造 map，因此 concrete
    // allocator 不要求 `Default`。
    let allocator_where = if container == MapContainerKind::BTreeMap {
        match &node.site_.alloc_ {
            AllocatorKind::Param { ident, .. } => {
                quote! { , #ident: ::core::alloc::AllocatorClone }
            }
            AllocatorKind::Concrete(ty) => {
                quote! { , #ty: ::core::alloc::AllocatorClone }
            }
            AllocatorKind::None => quote! {},
        }
    } else {
        quote! {}
    };
    let tag_width = &ctx.tag_width_;
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = enc_machine_name_(ctx, ordinal_value, "_Map");
    let definition = quote! {
        /// denco 内部：自由 map 编码 generator 的状态机状态。
        #[allow(non_camel_case_types)]
        enum #state_name<__DencoEncChild> {
            /// 尚未发 `WriteMapBegin`。
            Start,
            /// entry 位置：下一个 entry 或 `WriteMapEnd`。
            Entry,
            /// 当前 entry 的 value 子 generator 已激活。
            Value(__DencoEncChild),
            /// 已发 `WriteEntryEnd`，等待 ack 后推进。
            AfterEntry,
            /// 已发 `WriteMapEnd`。
            End,
        }

        /// denco 内部：自由 map 编码 generator（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*>
        where
            #decl_ty: 'v
            #allocator_where,
        {
            data_: #data_ty,
            config_: ::abs_denco::message::MessageConfig,
            #factory_field
            state_: #state_name<#child_ty>,
            offset_: usize,
            done_: bool,
        }

        impl<#(#generics),*> #name<#(#args),*>
        where
            #decl_ty: 'v
            #allocator_where,
        {
            /// 构造自由 map generator。
            fn new_(
                data: #data_ty,
                config: ::abs_denco::message::MessageConfig,
                #factory_param
            ) -> Self {
                Self {
                    data_: data,
                    config_: config,
                    #factory_init
                    state_: #state_name::Start,
                    offset_: 0usize,
                    done_: false,
                }
            }

            /// 取当前 entry 的 value 子 generator 的可变引用。
            fn __denco_child_mut_(
                &mut self,
            ) -> ::core::option::Option<&mut #child_ty> {
                match &mut self.state_ {
                    #state_name::Value(__child) => ::core::option::Option::Some(__child),
                    _ => ::core::option::Option::None,
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageEncoder<'v> for #name<#(#args),*>
        where
            #decl_ty: 'v
            #allocator_where,
        {
            type Value = #decl_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn next(&mut self) -> ::abs_denco::message::EncodeAction<'v> {
                loop {
                    match &mut self.state_ {
                        #state_name::Start => {
                            self.state_ = #state_name::Entry;
                            let __data: #data_ty = self.data_;
                            return ::abs_denco::message::EncodeAction::WriteMapBegin {
                                count: __data.len(),
                            };
                        }
                        #state_name::Entry => {
                            let __data: #data_ty = self.data_;
                            let __offset = self.offset_;
                            if __offset >= __data.len() {
                                self.state_ = #state_name::End;
                                return ::abs_denco::message::EncodeAction::WriteMapEnd;
                            }
                            let Some((__key, __value)) = __data.iter().nth(__offset) else {
                                self.state_ = #state_name::End;
                                return ::abs_denco::message::EncodeAction::WriteMapEnd;
                            };
                            let __child = #child_create;
                            self.state_ = #state_name::Value(__child);
                            return #key_action;
                        }
                        #state_name::Value(_) => {
                            let __action = match self.__denco_child_mut_() {
                                ::core::option::Option::Some(__child) => {
                                    ::abs_denco::message::TrMessageEncoder::next(__child)
                                }
                                ::core::option::Option::None => {
                                    self.done_ = true;
                                    return ::abs_denco::message::EncodeAction::Done;
                                }
                            };
                            if !matches!(
                                __action,
                                ::abs_denco::message::EncodeAction::Done
                            ) {
                                return __action;
                            }
                            self.state_ = #state_name::AfterEntry;
                        }
                        #state_name::AfterEntry => {
                            self.offset_ += 1usize;
                            self.state_ = #state_name::Entry;
                            return ::abs_denco::message::EncodeAction::WriteEntryEnd;
                        }
                        #state_name::End => {
                            self.done_ = true;
                            return ::abs_denco::message::EncodeAction::Done;
                        }
                    }
                }
            }

            fn ack(&mut self, ack: ::abs_denco::message::EncodeAck) {
                if matches!(&self.state_, #state_name::Value(_)) {
                    if let ::core::option::Option::Some(__child) = self.__denco_child_mut_() {
                        ::abs_denco::message::TrMessageEncoder::ack(__child, ack);
                    }
                }
            }
        }
    };
    definitions.push(definition);
    Ok(EncMachineTokens {
        definitions_: definitions,
        ident_: name,
        args_: args,
        generics_: generics,
        data_ty_: data_ty,
        factory_ty_: child_factory_ty,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// allocator 参数泛型收集
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 收集子树里用到的 allocator 参数索引（升序去重）。
///
/// 编码 generator 的 `data_: &'v 声明类型` 会引用声明里的 allocator 参数
/// （`Vec<u64, A>` 的 `A`），因此机器定义必须把对应 `A: Allocator` 泛型声明
/// 出来；这与解码侧收集 provider 是两件不同的事（编码不需要 provider）。
fn collect_allocator_params_(node: &Node, decl_ty: &Type, ctx: &EncMachineCtx<'_>) -> Vec<usize> {
    let mut out: Vec<usize> = Vec::new();
    collect_allocator_params_into_(node, decl_ty, ctx, &mut out);
    out.sort_unstable();
    out.dedup();
    out
}

fn collect_allocator_params_into_(
    node: &Node,
    decl_ty: &Type,
    ctx: &EncMachineCtx<'_>,
    out: &mut Vec<usize>,
) {
    let decl_ty = strip_option_ty_(decl_ty);
    if let AllocatorKind::Param { index, .. } = &node.site_.alloc_ {
        out.push(*index);
    }
    match &node.wire_ {
        Wire::Leaf(kind) => {
            if *kind == LeafKind::String
                && let AllocatorKind::Param { index, .. } = ctx.alloc_ctx_.leaf_allocator_(decl_ty)
            {
                out.push(index);
            }
        }
        Wire::Bytes { .. } => {}
        Wire::Seq { elem, .. } | Wire::Set { elem, .. } => {
            let elem_ty = schema_::sequence_elem_decl_ty_(decl_ty);
            collect_allocator_params_into_(elem, &elem_ty, ctx, out);
        }
        Wire::Slice { elem, .. } => {
            let elem_ty = schema_::borrowed_slice_elem_ty_(decl_ty);
            collect_allocator_params_into_(elem, &elem_ty, ctx, out);
        }
        Wire::Map { key, value, .. } => {
            let key_ty = schema_::map_key_ty_(decl_ty);
            let value_ty = schema_::map_value_ty_(decl_ty);
            collect_allocator_params_into_(key, &key_ty, ctx, out);
            collect_allocator_params_into_(value, &value_ty, ctx, out);
        }
        Wire::User => {
            for index in ctx.alloc_ctx_.child_provider_indices_(decl_ty) {
                out.push(index);
            }
        }
        // 泛型委托不经过父类型的 allocator provider。
        Wire::Delegate => {}
        // batch 6：数组 / owned 切片 / 单值包装递归收集（编码侧不需要容器自身
        // 的 allocator：数据源始终是借用的 `&'v [E]` / `&'v T`）。
        Wire::Array { elem, .. } => {
            let elem_ty = schema_::array_elem_decl_ty_(decl_ty);
            collect_allocator_params_into_(elem, &elem_ty, ctx, out);
        }
        Wire::OwnedSlice { elem, .. } => {
            let elem_ty = schema_::owned_slice_parts_(decl_ty)
                .map(|(elem_ty, _)| elem_ty)
                .unwrap_or_else(|| decl_ty.clone());
            collect_allocator_params_into_(elem, &elem_ty, ctx, out);
        }
        Wire::Wrapper { inner, .. } => {
            let inner_ty = schema_::wrapper_inner_ty_(decl_ty);
            collect_allocator_params_into_(inner, &inner_ty, ctx, out);
        }
        _ => {}
    }
}

/// allocator 参数泛型声明 tokens（`A: ::core::alloc::Allocator`）。
fn allocator_generic_decls_(indices: &[usize], ctx: &EncMachineCtx<'_>) -> Vec<TokenStream2> {
    indices
        .iter()
        .filter_map(|index| {
            ctx.alloc_ctx_
                .allocator_param_ident_(*index)
                .map(|ident| quote! { #ident: ::core::alloc::Allocator })
        })
        .collect()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 工具
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// generator 命名：`__DencoEnc_<Type>_<ordinal><suffix>`。
fn enc_machine_name_(ctx: &EncMachineCtx<'_>, ordinal: usize, suffix: &str) -> Ident {
    let owner = ctx.owner_ident_;
    format_ident!("__DencoEnc_{}_{}{}", owner, ordinal, suffix)
}

/// 状态机 enum 命名：`__DencoEncState_<Type>_<ordinal><suffix>`。
fn enc_state_name_(ctx: &EncMachineCtx<'_>, ordinal: usize) -> Ident {
    let owner = ctx.owner_ident_;
    format_ident!("__DencoEncState_{}_{}", owner, ordinal)
}

/// 取两个类型里出现具名生命周期（去重保序；`'v` 由调用方另加）。
fn extra_lifetimes_(left: &Type, right: &Type) -> Vec<TokenStream2> {
    let mut out = lifetimes_of_ty_(left);
    for lifetime in lifetimes_of_ty_(right) {
        if !out
            .iter()
            .any(|existing| existing.to_string() == lifetime.to_string())
        {
            out.push(lifetime);
        }
    }
    out
}

/// 扫描类型 tokens 里出现的具名生命周期（`'a` 等；跳过 `'static` / `'_`）。
///
/// 借用字段用户类型（`Inner<'a, A>`）作为元素时，generator 的
/// `data_: &'v Vec<Inner<'a, A>>` 与工厂签名都需要机器把 `'a` 声明为自己的
/// 泛型参数。类型 tokens 来自 `syn::Type`，生命周期只会以 `'ident` 形式出现。
fn lifetimes_of_ty_(ty: &Type) -> Vec<TokenStream2> {
    let text = quote! { #ty }.to_string();
    let mut out: Vec<TokenStream2> = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] != '\'' {
            index += 1usize;
            continue;
        }
        let mut end = index + 1usize;
        while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
            end += 1usize;
        }
        let name: String = chars[index + 1usize..end].iter().collect();
        if !name.is_empty() && name != "static" && name != "_" && name != "v" {
            let lifetime =
                zyn::syn::Lifetime::new(&format!("'{name}"), zyn::proc_macro2::Span::call_site());
            let tokens = quote! { #lifetime };
            if !out
                .iter()
                .any(|existing| existing.to_string() == tokens.to_string())
            {
                out.push(tokens);
            }
        }
        index = end;
    }
    out
}

/// 从泛型声明 tokens 提取泛型实参（ident / 生命周期）。
fn generic_args_(generics: &[TokenStream2]) -> Vec<TokenStream2> {
    generics
        .iter()
        .map(|generic| {
            let text = generic.to_string();
            let head = text
                .split(':')
                .next()
                .unwrap_or_default()
                .trim()
                .to_string();
            if head.starts_with('\'') {
                let lifetime = zyn::syn::Lifetime::new(&head, zyn::proc_macro2::Span::call_site());
                quote! { #lifetime }
            } else {
                let ident = Ident::new(&head, zyn::proc_macro2::Span::call_site());
                quote! { #ident }
            }
        })
        .collect()
}

/// 泛型声明去重（按 ident / 生命周期；`'v` 与递归子机的 provider 泛型会重复）。
fn dedupe_generics_(generics: &[TokenStream2]) -> Vec<TokenStream2> {
    let mut seen: Vec<String> = Vec::new();
    let mut lifetimes: Vec<TokenStream2> = Vec::new();
    let mut others: Vec<TokenStream2> = Vec::new();
    for generic in generics {
        let text = generic.to_string();
        let head = text
            .split(':')
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();
        if seen.contains(&head) {
            continue;
        }
        seen.push(head.clone());
        // 生命周期参数必须声明在类型 / const 参数之前，否则生成物的
        // `struct ...<'a, A>` 会报「lifetime parameters must be declared prior」。
        if head.starts_with('\'') {
            lifetimes.push(generic.clone());
        } else {
            others.push(generic.clone());
        }
    }
    lifetimes.extend(others);
    lifetimes
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 单测：生成物语法 / 命名 / 泛型收集（S2 CP1 基础设施自检）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[cfg(test)]
mod tests_ {
    use zyn::{
        proc_macro2::TokenStream as TokenStream2,
        quote::format_ident,
        syn::{Expr, File, Type, parse_str, parse2},
    };

    use super::{EncMachineCtorArgs, EncMachineCtx, emit_enc_machines_};
    use crate::{
        schema_::{
            AllocContext, AllocatorKind, LeafKind, MapContainerKind, SeqContainerKind,
            parse_schema_,
        },
        wire_::{BorrowPlan, ElemPosition, ElemSite, Node, Wire},
    };

    /// 构造位置语义。
    /// Build an element-site semantic record.
    fn site_(position: ElemPosition, optional: bool) -> ElemSite {
        ElemSite {
            position_: position,
            optional_: optional,
            alloc_: AllocatorKind::None,
            borrow_: BorrowPlan::Owned,
        }
    }

    /// 构造叶子节点。
    /// Build a leaf node.
    fn leaf_node_(kind: LeafKind, position: ElemPosition, optional: bool) -> Node {
        Node {
            site_: site_(position, optional),
            wire_: Wire::Leaf(kind),
        }
    }

    /// 构造序列节点。
    /// Build a sequence node.
    fn seq_node_(container: SeqContainerKind, elem: Node) -> Node {
        Node {
            site_: site_(ElemPosition::Field, false),
            wire_: Wire::Seq {
                container,
                elem: Box::new(elem),
            },
        }
    }

    /// 构造「map value 是裸用户类型」的节点（`BTreeMap<String, Inner>`）。
    /// Build a "bare user-typed map value" node (`BTreeMap<String, Inner>`).
    fn map_user_node_(container: MapContainerKind) -> Node {
        Node {
            site_: site_(ElemPosition::Field, false),
            wire_: Wire::Map {
                container,
                key: Box::new(leaf_node_(LeafKind::String, ElemPosition::MapKey, false)),
                value: Box::new(Node {
                    site_: site_(ElemPosition::MapValue, false),
                    wire_: Wire::User,
                }),
                hasher: None,
            },
        }
    }

    /// 断言一批生成物是合法 Rust（`syn::File`）。
    /// Assert the generated items are valid Rust (`syn::File`).
    ///
    /// - 目标 / Goal：generator 定义 tokens 语法正确。
    ///   / The generator definition tokens are syntactically valid.
    /// - 手段 / Method：逐条 `syn::parse2::<File>`。
    ///   / Parse each definition as `syn::File`.
    /// - 判定 / Criteria：全部解析成功（否则 panic 并打印失败 tokens）。
    ///   / All parse successfully (otherwise panic with the failing tokens).
    fn assert_definitions_parse_(definitions: &[TokenStream2]) {
        for (index, definition) in definitions.iter().enumerate() {
            if let Err(error) = parse2::<File>(definition.clone()) {
                panic!("第 {index} 个生成定义语法非法：{error}\n tokens = {definition}");
            }
        }
    }

    /// 断言构造表达式是合法表达式。
    /// Assert the constructor expression is valid.
    fn assert_ctor_parses_(ctor: &TokenStream2) {
        if let Err(error) = parse2::<Expr>(ctor.clone()) {
            panic!("生成的子机构造表达式语法非法：{error}\n tokens = {ctor}");
        }
    }

    /// 构造测试 schema（`Probe<A: Allocator>`）。
    /// Build the test schema (`Probe<A: Allocator>`).
    ///
    /// - 目标 / Goal：为 `AllocContext` 提供一个恰有 1 个 allocator 参数的类型。
    ///   / Provide `AllocContext` with a type that has exactly one allocator param.
    /// - 手段 / Method：解析最小 struct 的 `DeriveInput` 并走 `parse_schema_`。
    ///   / Parse a minimal struct `DeriveInput` through `parse_schema_`.
    /// - 判定 / Criteria：解析成功且 ident 为 `Probe`。
    ///   / Parsing succeeds and the ident is `Probe`.
    fn probe_schema_() -> crate::schema_::TypeSchema {
        let input: zyn::syn::DeriveInput =
            zyn::syn::parse_str("struct Probe<A: ::core::alloc::Allocator> { value: u64 }")
                .expect("测试 DeriveInput 应可解析");
        parse_schema_(&input).expect("测试 schema 应可解析")
    }

    /// 构造编码子机上下文（owner 为 schema ident）。
    /// Build the encode-machine context (owner is the schema ident).
    fn probe_ctx_<'a>(
        owner: &'a zyn::proc_macro2::Ident,
        alloc_ctx: &'a AllocContext,
    ) -> EncMachineCtx<'a> {
        EncMachineCtx {
            owner_ident_: owner,
            tag_width_: zyn::quote::quote! { ::abs_denco::message::TagWidth::U16 },
            alloc_ctx_: alloc_ctx,
            user_pair_names_: None,
        }
    }

    /// 验证叶子 generator 生成。
    /// Verify leaf generator generation.
    ///
    /// - 目标 / Goal：`u64` 叶子生成 `__DencoEnc_Probe_0` 且语法合法。
    ///   / A `u64` leaf yields `__DencoEnc_Probe_0` and valid syntax.
    /// - 手段 / Method：用 `u64` 叶子节点调 `emit_enc_machines_`。
    ///   / Call `emit_enc_machines_` with a `u64` leaf node.
    /// - 判定 / Criteria：定义可解析、类型含机器名、ctor 可解析、无注入泛型。
    ///   / Definitions parse, ty contains the name, ctor parses, no injected
    ///   generics (only `'v`).
    #[test]
    fn enc_leaf_machine_parses_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let ctx = probe_ctx_(&owner, &alloc_ctx);
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("u64").expect("类型应可解析");
        let node = leaf_node_(LeafKind::U64, ElemPosition::Field, false);
        let tokens = emit_enc_machines_(&node, &decl_ty, &mut ordinal, &ctx)
            .expect("叶子 generator 应可生成");
        assert_definitions_parse_(tokens.definitions_());
        assert!(
            tokens
                .machine_ty_tokens_()
                .to_string()
                .contains("__DencoEnc_Probe_0"),
            "generator 类型 tokens 应含生成名：{}",
            tokens.machine_ty_tokens_()
        );
        assert!(
            tokens.machine_generics_().is_empty(),
            "叶子 generator 不向父级注入泛型（'v 由父级提供）"
        );
        let ctor = tokens.machine_ctor_expr_(&EncMachineCtorArgs {
            data_: zyn::quote::quote! { __value },
            config_: zyn::quote::quote! { config },
            factory_: zyn::quote::quote! { () },
        });
        assert_ctor_parses_(&ctor);
    }

    /// 验证 `Vec<u64>` 序列 generator 生成。
    /// Verify `Vec<u64>` sequence generator generation.
    ///
    /// - 目标 / Goal：`Vec<u64>` 生成递归组合的序列 generator 且语法合法。
    ///   / `Vec<u64>` yields a recursively composed sequence generator with valid
    ///   syntax.
    /// - 手段 / Method：构造 Seq{container: Vec, elem: Leaf(U64)} 并生成。
    ///   / Build Seq{container: Vec, elem: Leaf(U64)} and emit.
    /// - 判定 / Criteria：两次定义（叶子 + 序列）可解析、顶层是序号 1 的序列机、
    ///   ctor 可解析。
    ///   / Two definitions parse, the top is the ordinal-1 seq machine, ctor parses.
    #[test]
    fn enc_seq_leaf_machine_parses_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let ctx = probe_ctx_(&owner, &alloc_ctx);
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Vec<u64>").expect("类型应可解析");
        let node = seq_node_(
            SeqContainerKind::Vec,
            leaf_node_(LeafKind::U64, ElemPosition::SeqElem, false),
        );
        let tokens = emit_enc_machines_(&node, &decl_ty, &mut ordinal, &ctx)
            .expect("序列 generator 应可生成");
        assert_definitions_parse_(tokens.definitions_());
        assert_eq!(
            tokens.definitions_().len(),
            2usize,
            "应生成叶子 + 序列两个定义"
        );
        assert!(
            tokens
                .machine_ty_tokens_()
                .to_string()
                .contains("__DencoEnc_Probe_1"),
            "顶层应是序号 1 的序列 generator：{}",
            tokens.machine_ty_tokens_()
        );
        let ctor = tokens.machine_ctor_expr_(&EncMachineCtorArgs {
            data_: zyn::quote::quote! { &self.field },
            config_: zyn::quote::quote! { self.config_.clone() },
            factory_: zyn::quote::quote! { () },
        });
        assert_ctor_parses_(&ctor);
    }

    /// 验证 `Vec<Option<u64>>`（元素位置 Option）generator 生成。
    /// Verify `Vec<Option<u64>>` (element-position Option) generator.
    ///
    /// - 目标 / Goal：None 元素写 `WriteValue{Unit, Null}`，Some 创建子 generator。
    ///   / `None` writes `WriteValue{Unit, Null}` and `Some` creates a child.
    /// - 手段 / Method：元素 site.optional = true 并生成序列 generator。
    ///   / Set element site.optional = true and emit the seq generator.
    /// - 判定 / Criteria：定义可解析且包含 `TokenKind::Unit` 与 `EncodeValue::Null`。
    ///   / Definitions parse and contain `TokenKind::Unit` and `EncodeValue::Null`.
    #[test]
    fn enc_seq_optional_leaf_machine_parses_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let ctx = probe_ctx_(&owner, &alloc_ctx);
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Vec<Option<u64>>").expect("类型应可解析");
        let node = seq_node_(
            SeqContainerKind::Vec,
            leaf_node_(LeafKind::U64, ElemPosition::SeqElem, true),
        );
        let tokens = emit_enc_machines_(&node, &decl_ty, &mut ordinal, &ctx)
            .expect("Option 序列 generator 应可生成");
        assert_definitions_parse_(tokens.definitions_());
        let text: TokenStream2 = tokens.definitions_().iter().cloned().collect();
        let text = text.to_string();
        assert!(text.contains("WriteValue"), "None 元素应写 WriteValue 动作");
        assert!(
            text.contains("EncodeValue :: Null"),
            "None 元素应写 EncodeValue::Null"
        );
    }

    /// 验证 `Vec<Inner>`（用户类型元素）复用父 generator 泛型。
    /// Verify `Vec<Inner>` (user element) reuses the parent generator generics.
    ///
    /// - 目标 / Goal：用户类型元素改为 `__EC{k}` / `__EF{k}` 泛型。
    ///   / A user element becomes `__EC{k}` / `__EF{k}` generics.
    /// - 手段 / Method：元素节点 `Wire::User`、声明类型 `Vec<Inner>`。
    ///   / A `Wire::User` element typed `Vec<Inner>`.
    /// - 判定 / Criteria：只生成 1 个定义、泛型含 `__EC0` 与 `__EF0`。
    ///   / Only one definition is generated and generics include `__EC0` /
    ///   `__EF0`.
    #[test]
    fn enc_seq_user_machine_generics_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let ctx = probe_ctx_(&owner, &alloc_ctx);
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Vec<Inner>").expect("类型应可解析");
        let node = seq_node_(
            SeqContainerKind::Vec,
            Node {
                site_: site_(ElemPosition::SeqElem, false),
                wire_: Wire::User,
            },
        );
        let tokens = emit_enc_machines_(&node, &decl_ty, &mut ordinal, &ctx)
            .expect("用户类型序列 generator 应可生成");
        assert_definitions_parse_(tokens.definitions_());
        assert_eq!(
            tokens.definitions_().len(),
            1usize,
            "用户类型元素不应生成额外 generator"
        );
        let generics: String = tokens
            .machine_generics_()
            .iter()
            .map(|generic| generic.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(generics.contains("__EC0"), "泛型应含 __EC0：{generics}");
        assert!(generics.contains("__EF0"), "泛型应含 __EF0：{generics}");
        assert_eq!(
            tokens.factory_ty_().to_string().trim(),
            "__EF0",
            "用户元素 generator 的工厂类型应是 __EF0"
        );
    }

    /// 验证 `Vec<Vec<u64>>` 递归组合生成两台序列 generator。
    /// Verify `Vec<Vec<u64>>` recursively yields two sequence generators.
    ///
    /// - 目标 / Goal：嵌套序列由递归 generator 组合，机器数等于树节点数。
    ///   / Nested sequences compose recursively with one machine per tree node.
    /// - 手段 / Method：构造 Seq{Seq{Leaf}} 并生成。
    ///   / Build Seq{Seq{Leaf}} and emit.
    /// - 判定 / Criteria：3 个定义可解析、序号游标推进 3 次。
    ///   / Three definitions parse and the ordinal cursor advances three times.
    #[test]
    fn enc_nested_seq_machines_parse_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let ctx = probe_ctx_(&owner, &alloc_ctx);
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Vec<Vec<u64>>").expect("类型应可解析");
        let inner = seq_node_(
            SeqContainerKind::Vec,
            leaf_node_(LeafKind::U64, ElemPosition::SeqElem, false),
        );
        let node = seq_node_(SeqContainerKind::Vec, inner);
        let tokens =
            emit_enc_machines_(&node, &decl_ty, &mut ordinal, &ctx).expect("嵌套序列应可生成");
        assert_definitions_parse_(tokens.definitions_());
        assert_eq!(
            tokens.definitions_().len(),
            3usize,
            "嵌套两层序列 + 叶子应有 3 个 generator 定义"
        );
        assert_eq!(ordinal, 3usize, "序号游标应按先序遍历推进 3 次");
    }

    /// 验证 map value 是裸用户类型时生成用户 value 子 generator。
    /// Verify the map generator with a bare user-typed value.
    ///
    /// - 目标 / Goal：`BTreeMap<String, Inner>` 的 value 分支复用 `__EC0` / `__EF0`
    ///   泛型（批次 5），生成物语法合法。
    ///   / The `BTreeMap<String, Inner>` value branch reuses the `__EC0` / `__EF0`
    ///   generics (batch 5) and the generated items are syntactically valid.
    /// - 手段 / Method：构造 map + `Wire::User` value 节点，带
    ///   `user_pair_names_` 调 `emit_enc_machines_`。
    ///   / Build a map node with a `Wire::User` value and call
    ///   `emit_enc_machines_` with `user_pair_names_`.
    /// - 判定 / Criteria：定义可解析、含 `__EC0` / `__EF0` 泛型、只生成 1 份
    ///   generator 定义（用户子 generator 复用父 generator）。
    ///   / Definitions parse, mention the `__EC0` / `__EF0` generics, and only one
    ///   generator definition is emitted (the user subgenerator is reused).
    #[test]
    fn enc_map_user_machine_parses_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let child = format_ident!("__EC0");
        let factory = format_ident!("__EF0");
        let mut ctx = probe_ctx_(&owner, &alloc_ctx);
        ctx.user_pair_names_ = Some((&child, &factory));
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("BTreeMap<String, Inner>").expect("类型应可解析");
        let node = map_user_node_(MapContainerKind::BTreeMap);
        let tokens = emit_enc_machines_(&node, &decl_ty, &mut ordinal, &ctx)
            .expect("map 用户 value 应可生成");
        assert_definitions_parse_(tokens.definitions_());
        assert_eq!(
            tokens.definitions_().len(),
            1usize,
            "用户 value 不新造 generator 定义"
        );
        let text: TokenStream2 = tokens.definitions_().iter().cloned().collect();
        let text = text.to_string();
        assert!(
            text.contains("__EC0"),
            "generator 应复用 __EC0 泛型：{text}"
        );
        assert!(
            text.contains("__EF0"),
            "generator 应复用 __EF0 泛型：{text}"
        );
        assert!(
            tokens.machine_ty_tokens_().to_string().contains("_Map"),
            "generator 类型名应含 _Map：{}",
            tokens.machine_ty_tokens_()
        );
    }
}
