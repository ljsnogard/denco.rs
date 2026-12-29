//! 可组合容器子机（解码侧）生成器（S2 基础设施，**非公开 API**）。
//!
//! S2 起 `Wire` 树上的容器节点不再由父 parser 内联展开，而是生成一个**私有
//! 泛型子机类型**（`__DencoDec_<Type>_<n>`），实现
//! [`TrMessageDecoder`](::abs_denco::message::TrMessageDecoder)，像现有用户类型
//! 子机一样被父机静态组合。子机形状与 probe（`.tmp/recursive-container-probe`）
//! 的实测结论一一对应：
//!
//! - **叶子也是子机**：`start()` 请求 `NeedValue{kind}`，收到值即 `Done`；叶子
//!   「声明类型 → 槽值」的转换复用既有 `build_leaf_store_`，wire 行为与内联
//!   arm 一致；
//! - **序列容器子机**：`SeqBegin` 分配缓冲 + 创建首个子机；子机 `Done` 后收
//!   元素、创建下一个子机；`SeqEnd` 收尾。用 `child_started_` 区分「子机刚
//!   start、尚未消费事件」与「子机已进入自己的容器」两态（probe 的逻辑坑 4）；
//! - **元素位置 `Option`**（`Vec<Option<E>>`）：元素槽是 `Option<E::Output>`，
//!   `NeedElemOrEnd.allow_null = true`，`TokenEvent::Null` 推入 `None` 并创建
//!   下一个子机；容器种类决定 push / insert；
//! - **字段位置 `Option<容器>`**：由 [`emit_dec_option_field_machine_`] 生成
//!   `or_null()` 适配器子机；与元素位置路径**不可混用**（PLAN D3）；
//! - **用户类型元素**：不生成新子机，复用父 parser 的 `__C{k}` / `__F{k}`
//!   泛型（工厂 `Fn(&P, &MessageConfig) -> C + Copy`，无捕获）。
//!
//! # 接线
//!
//! S3 起所有容器形态都经本模块生成机器（批次开关已删除），由 `decode_.rs`
//! 调用 [`emit_dec_machines_`]，用 [`DecMachineTokens`] 的四部分接线：
//!
//! - [`DecMachineTokens::machine_ty_tokens_`]：parser 槽类型；
//! - [`DecMachineTokens::machine_ctor_expr_`]：构造表达式（父机提供 4 个实参）；
//! - [`DecMachineTokens::machine_generics_`]：注入父 parser `impl<...>` 的泛型
//!   （`__C{k}` / `__F{k}` / provider）；
//! - [`DecMachineTokens::definitions_`]：机器类型定义。
//!
//! # 泛型 / provider 收集约定（CP1 限制）
//!
//! 一个机器的泛型 = 子树内 provider 泛型（`__P_i` + allocator 参数 `A_i`）+ 子树
//! 内用户类型元素子机的 `__C{k}` / `__F{k}` 对。CP1 只支持「同一子树至多一个
//! allocator provider 索引」：批次 1/2 的全部形态（`Vec<leaf>` / `Vec<User>`）
//! 都满足；多索引子树（多 allocator 参数类型）在后续批次扩展为元组 provider。
#![allow(dead_code)]

use zyn::{
    proc_macro2::{Ident, TokenStream as TokenStream2},
    quote::{format_ident, quote},
    syn::{Error, Result, Type},
};

use crate::{
    decode_::build_leaf_store_,
    schema_::{
        self, AllocContext, AllocatorKind, LeafKind, MapContainerKind, SeqContainerKind,
        WrapperKind, strip_option_ty_,
    },
    wire_::{BorrowPlan, Node, Wire},
};

/// 解码子机生成上下文（由 `decode_.rs` 在 expand 阶段构造）。
pub(crate) struct DecMachineCtx<'a> {
    /// 生成物所属用户类型的 ident（机器命名 `__DencoDec_<Type>_<n>`）。
    pub(crate) owner_ident_: &'a Ident,
    /// 父类型声明的 tag 宽度 tokens（容器机没有字段 key；只用于满足
    /// `TrMessageDecoder::TAG_WIDTH` 常量）。
    pub(crate) tag_width_: TokenStream2,
    /// 声明类型解析上下文（叶子 allocator / 子用户类型 provider 索引）。
    pub(crate) alloc_ctx_: &'a AllocContext,
    /// 用户类型元素子机复用父 parser 既有泛型的 ident 对（`__CV{n}` / `__CVF{n}`）。
    ///
    /// 批次 2（`user_seq`）起使用：机器定义内部以这两个 ident 声明 C/F 泛型，
    /// 从而直接复用父 parser 已生成的用户子机族（因此**无需**再向 parser 注入
    /// 机器泛型）；为 `None` 时机器按自身遍历序号生成 `__MC{n}` / `__MF{n}`
    /// （供未接线的后续批次自检使用）。
    pub(crate) user_pair_names_: Option<(&'a Ident, &'a Ident)>,
}

/// 构造子机时的 4 个实参表达式（CP2 由父 parser 上下文填写）。
///
/// 位置与机器 `new_` 的固定签名一一对应；机器不需要的实参由调用方传 `()`。
pub(crate) struct DecMachineCtorArgs {
    /// `MessageConfig` 值（父机 `self.config_` 的拷贝）。
    pub(crate) config_: TokenStream2,
    /// 自身容器 allocator 的 provider 值；机器不需要 provider 时传 `()`。
    pub(crate) provider_: TokenStream2,
    /// 传给用户类型元素工厂的 provider 引用；机器无用户元素时传 `()`。
    pub(crate) child_provider_: TokenStream2,
    /// 用户类型元素工厂值；机器无用户元素时传 `()`。
    pub(crate) factory_: TokenStream2,
}

/// 一个相对独立的解码子机生成结果。
pub(crate) struct DecMachineTokens {
    /// 机器定义 tokens（先子后父；直接拼进用户 crate）。
    definitions_: Vec<TokenStream2>,
    /// 机器类型 ident（`__DencoDec_<Type>_<n>`）。
    ident_: Ident,
    /// 机器泛型实参（与 `generics_` 同序）。
    args_: Vec<TokenStream2>,
    /// 必须注入父 parser `impl<...>` 的泛型声明。
    generics_: Vec<TokenStream2>,
    /// 自身 allocator 的 provider 类型（`None` 表示机器不需要 provider）。
    provider_ty_: Option<TokenStream2>,
    /// 用户元素工厂的 provider 形参类型（`None` 表示无用户元素）。
    child_provider_ty_: Option<TokenStream2>,
    /// 用户元素工厂类型（`None` 表示无用户元素）。
    factory_ty_: Option<TokenStream2>,
    /// 本机自身 allocator 的 provider 索引（CP1 单 provider；`None` 表示不需要）。
    provider_index_: Option<usize>,
    /// 用户元素工厂的 child provider 索引（`None` 表示子类型没有 allocator 实参）。
    child_provider_index_: Option<usize>,
    /// 递归子机 trait impl 需要的额外 where 谓词（集合元素的 `Ord`/`Eq`、具体
    /// allocator 的 `Default` 等）。父机把这些谓词并入自己的 impl where 子句，
    /// 否则 `Vec<BTreeSet<..>>` / `Vec<Vec<T, Global>>` 这类嵌套组合在父机里
    /// 无法证明子机 impl 的约束。
    predicates_: Vec<TokenStream2>,
}

impl DecMachineTokens {
    /// 机器类型 tokens（含泛型实参），作为父机槽类型使用。
    pub(crate) fn machine_ty_tokens_(&self) -> TokenStream2 {
        let ident = &self.ident_;
        let args = &self.args_;
        ty_tokens_(ident, args)
    }

    /// 机器构造表达式模板（用 [`DecMachineCtorArgs`] 的 4 个表达式填充）。
    pub(crate) fn machine_ctor_expr_(&self, args: &DecMachineCtorArgs) -> TokenStream2 {
        self.ctor_call_(
            &args.config_,
            &args.provider_,
            &args.child_provider_,
            &args.factory_,
        )
    }

    /// 必须注入父 parser `impl<...>` 的泛型声明。
    pub(crate) fn machine_generics_(&self) -> &[TokenStream2] {
        &self.generics_
    }

    /// 机器定义 tokens（先子后父）。
    pub(crate) fn definitions_(&self) -> &[TokenStream2] {
        &self.definitions_
    }

    /// 该机器 `new_` 的 provider 形参类型（不需要时为 `()`）。
    pub(crate) fn provider_ty_(&self) -> TokenStream2 {
        self.provider_ty_.clone().unwrap_or_else(|| quote! { () })
    }

    /// 该机器 `new_` 的 child provider 形参类型（无用户元素时为 `()`）。
    pub(crate) fn child_provider_ty_(&self) -> TokenStream2 {
        self.child_provider_ty_
            .clone()
            .unwrap_or_else(|| quote! { () })
    }

    /// 该机器 `new_` 的工厂形参类型（无用户元素时为 `()`）。
    pub(crate) fn factory_ty_(&self) -> TokenStream2 {
        self.factory_ty_.clone().unwrap_or_else(|| quote! { () })
    }

    /// 本机自身 allocator 的 provider 索引（CP1 单 provider；`None` 表示不需要）。
    pub(crate) fn provider_index_(&self) -> Option<usize> {
        self.provider_index_
    }

    /// 用户元素工厂的 child provider 索引（`None` 表示子类型没有 allocator 实参）。
    pub(crate) fn child_provider_index_(&self) -> Option<usize> {
        self.child_provider_index_
    }

    /// 本机是否需要 provider 实参。
    pub(crate) fn needs_provider_(&self) -> bool {
        self.provider_ty_.is_some()
    }

    /// 本机是否需要 child provider 实参。
    pub(crate) fn needs_child_provider_(&self) -> bool {
        self.child_provider_ty_.is_some()
    }

    /// 本机是否需要工厂实参。
    pub(crate) fn needs_factory_(&self) -> bool {
        self.factory_ty_.is_some()
    }

    /// 构造本机的表达式：`__DencoDec_<T>_<n>::new_(...)`。
    fn ctor_call_(
        &self,
        config_: &TokenStream2,
        provider_: &TokenStream2,
        child_provider_: &TokenStream2,
        factory_: &TokenStream2,
    ) -> TokenStream2 {
        let ident = &self.ident_;
        let generic_args = &self.args_;
        if generic_args.is_empty() {
            quote! {
                #ident::new_(#config_, #provider_, #child_provider_, #factory_)
            }
        } else {
            quote! {
                #ident::<#(#generic_args),*>::new_(
                    #config_, #provider_, #child_provider_, #factory_,
                )
            }
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 入口
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 为一个 `Wire` 节点（及其子树）生成解码子机定义。
///
/// `decl_ty` 是该节点在用户类型声明里的类型（可带外层 `Option`）；`ordinal`
/// 是先序遍历游标，保证同一 derive 内机器命名唯一。
///
/// # Errors
///
/// 覆盖 `Leaf` / owned `Bytes` / `Seq` / `Set` / 借用切片 `Slice` 及其递归组合；
/// 借用叶子与 map、数组、owned 切片、包装、enum payload 在对应批次接入前返回
/// 错误（调用方保证只在对应 flag 打开时调用）。
pub(crate) fn emit_dec_machines_(
    node: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &DecMachineCtx<'_>,
) -> Result<DecMachineTokens> {
    let decl_ty = strip_option_ty_(decl_ty).clone();
    match &node.wire_ {
        Wire::Leaf(kind) => {
            emit_dec_leaf_machine_(*kind, &decl_ty, &node.site_.alloc_, ordinal, ctx)
        }
        Wire::Bytes { mutable } => match node.site_.borrow_ {
            // 借用 Bytes（`&'l [u8]` / `&'l mut [u8]`）是即时拷贝叶子（不是容器）。
            BorrowPlan::CopyIntoArena => {
                emit_dec_borrowed_leaf_machine_(*mutable, &decl_ty, ordinal, ctx)
            }
            _ => {
                if *mutable {
                    return Err(Error::new_spanned(
                        &decl_ty,
                        "解码子机（S2 CP1）暂未覆盖 `&'a mut [u8]` 借用 Bytes",
                    ));
                }
                emit_dec_leaf_machine_(LeafKind::Bytes, &decl_ty, &node.site_.alloc_, ordinal, ctx)
            }
        },
        // 借用 `&'l str`：即时拷贝叶子（不是容器）。
        Wire::Str => emit_dec_borrowed_leaf_machine_(false, &decl_ty, ordinal, ctx),
        Wire::Seq { container, elem }
        | Wire::Set {
            container, elem, ..
        } => emit_dec_seq_machine_(*container, node, elem, &decl_ty, ordinal, ctx),
        Wire::Slice { mutable, elem } => {
            emit_dec_slice_machine_(*mutable, node, elem, &decl_ty, ordinal, ctx)
        }
        Wire::Map {
            container,
            key,
            value,
            ..
        } => emit_dec_map_machine_(*container, node, key, value, &decl_ty, ordinal, ctx),
        // batch 6：定长数组 `[T; N]`（leaf / 借 leaf / 用户类型元素）。
        Wire::Array { len, elem } => emit_dec_list_machine_(
            ListKind::Array { len_: *len },
            node,
            elem,
            &decl_ty,
            ordinal,
            ctx,
        ),
        // batch 6：owned 切片 `Box<[T],A>` / `Rc<[T],A>` / `Arc<[T],A>`。
        Wire::OwnedSlice { elem, .. } => emit_dec_list_machine_(
            ListKind::OwnedSlice {
                allocator_: node.site_.alloc_.clone(),
            },
            node,
            elem,
            &decl_ty,
            ordinal,
            ctx,
        ),
        // batch 6：单值包装 `Box/Rc/Arc<T>`。
        Wire::Wrapper { container, inner } => {
            emit_dec_wrapper_machine_(*container, node, inner, &decl_ty, ordinal, ctx)
        }
        Wire::User => Err(Error::new_spanned(
            &decl_ty,
            "解码子机（S2 CP1）暂未覆盖裸用户类型节点（由父 parser 的用户子机处理）",
        )),
        Wire::Delegate => Err(Error::new_spanned(
            &decl_ty,
            "内部错误：泛型委托字段由父 parser 直接转发子机，不应进入容器子机",
        )),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 叶子子机
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成叶子子机（标量 / `()` / `String<A>` / owned `Vec<u8, A>`）。
///
/// 「声明类型 → 槽值」的转换完全交给既有
/// [`build_leaf_store_`](crate::decode_::build_leaf_store_)（`from_str_in` vs
/// `Into::into`、Bytes 分配等宏层知识），因此 wire 行为与现有内联 arm 一致。
fn emit_dec_leaf_machine_(
    kind: LeafKind,
    decl_ty: &Type,
    site_allocator: &AllocatorKind,
    ordinal: &mut usize,
    ctx: &DecMachineCtx<'_>,
) -> Result<DecMachineTokens> {
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = dec_machine_name_(ctx, ordinal_value, "");
    let out_ty = decl_ty;
    // 叶子自己的 provider：`String<A>` 取声明类型上的 allocator 实参；owned
    // Bytes（`Vec<u8, A>`）取节点 site 上的 allocator。
    let leaf_allocator = if kind == LeafKind::String {
        ctx.alloc_ctx_.leaf_allocator_(decl_ty)
    } else {
        site_allocator.clone()
    };
    let provider = ProviderSpec::from_allocator_(&leaf_allocator);
    let generics = provider.generic_decls_(ctx)?;
    let args = generic_args_(&generics);
    let provider_ty = provider.type_tokens_();
    let provider_field = provider.field_tokens_(ctx)?;
    let token_kind = kind.token_kind();
    let tag_width = &ctx.tag_width_;
    let store = build_leaf_store_(
        kind,
        &format_ident!("value_"),
        false,
        site_allocator,
        decl_ty,
        ctx.alloc_ctx_,
    );
    let provider_decl = provider_field
        .as_ref()
        .map(|(field, ty)| quote! { #field: #ty, });
    let provider_param = match &provider_field {
        Some((_, ty)) => quote! { provider: #ty, },
        None => quote! { _provider: (), },
    };
    let provider_init = provider_field
        .as_ref()
        .map(|(field, _)| quote! { #field: provider, });
    let definition = quote! {
        /// denco 内部：叶子解码子机（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*> {
            value_: ::core::option::Option<#out_ty>,
            #provider_decl
        }

        impl<#(#generics),*> #name<#(#args),*> {
            /// 构造叶子子机；`provider` / `child_provider` / `factory` 与容器
            /// 子机保持统一的四参签名（后两者对叶子无意义）。
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #provider_param
                _child_provider: (),
                _factory: (),
            ) -> Self {
                let _ = config;
                Self {
                    value_: ::core::option::Option::None,
                    #provider_init
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageDecoder for #name<#(#args),*> {
            type Output = #out_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                ::abs_denco::message::DecodeAction::NeedValue { kind: #token_kind }
            }

            fn on_event(
                &mut self,
                event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                use ::abs_denco::message::TrMessageError;
                match event {
                    ::abs_denco::message::TokenEvent::Value { kind, value } => {
                        if kind != #token_kind {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                        #store
                        ::core::result::Result::Ok(::abs_denco::message::DecodeAction::Done)
                    }
                    _ => ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    ),
                }
            }

            fn finish(self) -> ::core::result::Result<Self::Output, Self> {
                match self.value_ {
                    ::core::option::Option::Some(__value) => {
                        ::core::result::Result::Ok(__value)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }
    };
    Ok(DecMachineTokens {
        definitions_: vec![definition],
        ident_: name,
        args_: args,
        generics_: generics,
        provider_ty_: provider_field.as_ref().map(|_| provider_ty),
        child_provider_ty_: None,
        factory_ty_: None,
        provider_index_: provider.index_,
        child_provider_index_: None,
        predicates_: Vec::new(),
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 序列 / 集合容器子机
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成序列 / 集合容器子机（元素是 leaf 机器或用户类型子机）。
fn emit_dec_seq_machine_(
    container: SeqContainerKind,
    node: &Node,
    elem: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &DecMachineCtx<'_>,
) -> Result<DecMachineTokens> {
    let elem_decl_ty = schema_::sequence_elem_decl_ty_(decl_ty);
    let elem_optional = elem.site_.optional_;
    if container.is_set_() && elem_optional {
        return Err(Error::new_spanned(
            decl_ty,
            "集合容器的元素位置不接受显式 null（schema 本应已拒绝）",
        ));
    }
    let provider = ProviderSpec::collect_(node, decl_ty, ctx)?;
    let provider_ty = provider.type_tokens_();
    let provider_field = provider.field_tokens_(ctx)?;
    let mut definitions: Vec<TokenStream2> = Vec::new();
    let mut generics: Vec<TokenStream2> = Vec::new();
    // 元素子机：用户类型复用父 parser 泛型；其它形态递归生成具体机器。
    struct ChildPlan {
        ty_: TokenStream2,
        output_ty_: TokenStream2,
        factory_ty_: Option<TokenStream2>,
        child_provider_ty_: Option<TokenStream2>,
        child_provider_index_: Option<usize>,
        ctor_: TokenStream2,
        user_: bool,
    }
    let mut child_predicates: Vec<TokenStream2> = Vec::new();
    let child = if matches!(elem.wire_, Wire::User) {
        let pair_ordinal = *ordinal;
        *ordinal += 1usize;
        // 批次 2：复用父 parser 的用户子机泛型 ident（无 injection）；其余批次
        // 走自增命名（`__MC{n}` / `__MF{n}`），与 CP1 的探针形状一致。
        let (child_ident, factory_ident) = match ctx.user_pair_names_ {
            Some((child_ident, factory_ident)) => (child_ident.clone(), factory_ident.clone()),
            None => (
                format_ident!("__MC{}", pair_ordinal),
                format_ident!("__MF{}", pair_ordinal),
            ),
        };
        let child_provider_ty = user_child_provider_ty_(&elem_decl_ty, ctx)?;
        // 借用字段用户类型（`Inner<'a, A>`）的 lifetime 作为机器泛型声明。
        for lifetime in lifetimes_of_ty_(&elem_decl_ty) {
            generics.push(lifetime);
        }
        for decl in provider.generic_decls_(ctx)? {
            generics.push(decl);
        }
        generics.push(quote! {
            #child_ident: ::abs_denco::message::TrMessageDecoder<Output = #elem_decl_ty>
        });
        generics.push(quote! {
            #factory_ident: ::core::ops::Fn(
                &#child_provider_ty,
                &::abs_denco::message::MessageConfig,
            ) -> #child_ident
                + ::core::marker::Copy
        });
        ChildPlan {
            // 元素输出类型直接写**声明类型**（机器契约保证 `Output = 声明类型`）：
            // 用 `<C as TrMessageDecoder>::Output` 投影会把子机 impl 的额外谓词
            // （如 `A: 'l`）泄漏到父机 struct 定义（E0309）。
            output_ty_: quote! { #elem_decl_ty },
            ty_: quote! { #child_ident },
            factory_ty_: Some(quote! { #factory_ident }),
            child_provider_ty_: user_child_provider_option_(&child_provider_ty),
            child_provider_index_: child_provider_index_(&elem_decl_ty, ctx)?,
            ctor_: quote! {},
            user_: true,
        }
    } else {
        for decl in provider.generic_decls_(ctx)? {
            generics.push(decl);
        }
        let child = emit_dec_machines_(elem, &elem_decl_ty, ordinal, ctx)?;
        definitions.extend(child.definitions_.iter().cloned());
        for decl in child.generics_.iter() {
            generics.push(decl.clone());
        }
        child_predicates.extend(child.predicates_.iter().cloned());
        let child_ty = child.machine_ty_tokens_();
        let child_provider_expr = if child.needs_provider_() {
            let field = provider_field
                .as_ref()
                .map(|(field, _)| field)
                .ok_or_else(|| {
                    Error::new(
                        zyn::proc_macro2::Span::call_site(),
                        "内部错误：递归子机需要 provider 但父机未收集到 provider",
                    )
                })?
                .clone();
            quote! { self.#field.clone() }
        } else {
            quote! { () }
        };
        let child_child_provider_expr = if child.needs_child_provider_() {
            quote! { self.__child_provider_.clone() }
        } else {
            quote! { () }
        };
        let child_factory_expr = if child.needs_factory_() {
            quote! { self.__factory_ }
        } else {
            quote! { () }
        };
        let ctor = child.ctor_call_(
            &quote! { self.config_.clone() },
            &child_provider_expr,
            &child_child_provider_expr,
            &child_factory_expr,
        );
        ChildPlan {
            output_ty_: quote! { #elem_decl_ty },
            ty_: child_ty,
            factory_ty_: child.factory_ty_.clone(),
            child_provider_ty_: child.child_provider_ty_.clone(),
            child_provider_index_: child.child_provider_index_,
            ctor_: ctor,
            user_: false,
        }
    };
    let child_ty = child.ty_.clone();
    let child_output_ty = child.output_ty_.clone();
    let child_factory_ty = child.factory_ty_.clone();
    let child_child_provider_ty = child.child_provider_ty_.clone();
    let child_is_user = child.user_;
    let child_provider_index = child.child_provider_index_;
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    let slot_ty = if elem_optional {
        quote! { ::core::option::Option<#child_output_ty> }
    } else {
        child_output_ty.clone()
    };
    let allocator = &node.site_.alloc_;
    let hasher = match &node.wire_ {
        Wire::Set { hasher, .. } => hasher.clone(),
        _ => None,
    };
    let container_ty = container_ty_tokens_(container, &slot_ty, allocator, hasher.as_ref());
    let buffer_new = container.new_expr_(allocator, hasher.as_ref());
    let push_value = container.push_stmt_(quote! { __buffer }, quote! { __value });
    let push_null =
        container.push_stmt_(quote! { __buffer }, quote! { ::core::option::Option::None });
    // 子机在父机内的构造表达式。
    let child_ctor = child.ctor_.clone();
    let child_expr = if child_is_user {
        let child_provider_expr = child_child_provider_ty
            .as_ref()
            .map(|_| quote! { &self.__child_provider_ })
            .unwrap_or_else(|| quote! { &() });
        quote! { (self.__factory_)(#child_provider_expr, &self.config_) }
    } else {
        child_ctor
    };
    let value_expr = if elem_optional {
        quote! { ::core::option::Option::Some(__output) }
    } else {
        quote! { __output }
    };
    let elem_or_end = proj_elem_or_end_expr_(elem_optional);
    // 元素位置显式 null 的事件形态按元素种类分流（PLAN D3）：
    // - leaf 元素：token 层发 `Value { kind, value: ValueRef::Null }`；
    // - 容器元素（用户类型 / 嵌套容器）：token 层发 `TokenEvent::Null`。
    let null_match = if !elem_optional {
        quote! {}
    } else if let Some(kind) = elem_leaf_null_kind_(elem) {
        let token_kind = kind.token_kind();
        quote! {
            if matches!(
                event,
                ::abs_denco::message::TokenEvent::Value {
                    kind: #token_kind,
                    value: ::abs_denco::message::ValueRef::Null,
                }
            ) {
                let Some(__buffer) = self.buffer_.as_mut() else {
                    return ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    );
                };
                #push_null
                return self.__denco_begin_next_();
            }
        }
    } else {
        quote! {
            if matches!(event, ::abs_denco::message::TokenEvent::Null) {
                let Some(__buffer) = self.buffer_.as_mut() else {
                    return ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    );
                };
                #push_null
                return self.__denco_begin_next_();
            }
        }
    };
    let null_branch = null_match;
    // 本机 new_ 的形参 / 字段（未使用的实参用 `_` 前缀避免 lint）。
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
    let child_provider_field = child_child_provider_ty
        .as_ref()
        .map(|ty| quote! { __child_provider_: #ty, });
    let child_provider_param = match &child_child_provider_ty {
        Some(ty) => quote! { child_provider: #ty, },
        None => quote! { _child_provider: (), },
    };
    let child_provider_init = child_child_provider_ty
        .as_ref()
        .map(|_| quote! { __child_provider_: child_provider, });
    let provider_field_decl = provider_field
        .as_ref()
        .map(|(field, ty)| quote! { #field: #ty, });
    let provider_param = match &provider_field {
        Some((_, ty)) => quote! { provider: #ty, },
        None => quote! { _provider: (), },
    };
    let provider_init = provider_field
        .as_ref()
        .map(|(field, _)| quote! { #field: provider, });
    // trait impl 的额外约束：集合 / 堆的元素比较，以及具体 allocator 的 Default。
    let mut predicates: Vec<TokenStream2> = Vec::new();
    match container {
        SeqContainerKind::BTreeSet | SeqContainerKind::BinaryHeap => {
            predicates.push(quote! { #slot_ty: ::core::cmp::Ord });
        }
        SeqContainerKind::HashSet => {
            predicates.push(quote! { #slot_ty: ::core::cmp::Eq + ::core::hash::Hash });
        }
        _ => {}
    }
    if let AllocatorKind::Concrete(_) = allocator {
        let alloc_ty = allocator.type_tokens_();
        predicates.push(quote! { #alloc_ty: ::core::default::Default });
    }
    match container {
        SeqContainerKind::BTreeSet => {
            // BTreeSet 的 `new_in` 要求 AllocatorClone（与 BTreeMap 一致）。
            match allocator {
                AllocatorKind::Param { ident, .. } => {
                    predicates.push(quote! { #ident: ::core::alloc::AllocatorClone });
                }
                AllocatorKind::Concrete(ty) => {
                    predicates.push(quote! { #ty: ::core::alloc::AllocatorClone });
                }
                AllocatorKind::None => {}
            }
        }
        SeqContainerKind::HashSet => {
            // 自定义 hasher：`S::default()` + `insert` 需要 BuildHasher。
            if let Some(hasher) = &hasher {
                predicates.push(quote! {
                    #hasher: ::core::default::Default + ::core::hash::BuildHasher
                });
            }
            if let AllocatorKind::Concrete(ty) = allocator {
                predicates.push(quote! { #ty: ::core::alloc::Allocator });
            }
        }
        _ => {}
    }
    predicates.extend(child_predicates.iter().cloned());
    let where_tokens = if predicates.is_empty() {
        quote! {}
    } else {
        quote! { where #(#predicates),* }
    };
    let tag_width = &ctx.tag_width_;
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = dec_machine_name_(ctx, ordinal_value, "");
    let definition = quote! {
        /// denco 内部：序列 / 集合解码子机（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*> #where_tokens {
            config_: ::abs_denco::message::MessageConfig,
            #factory_field
            #child_provider_field
            #provider_field_decl
            child_: ::core::option::Option<#child_ty>,
            child_started_: bool,
            buffer_: ::core::option::Option<#container_ty>,
            done_: ::core::option::Option<#container_ty>,
        }

        impl<#(#generics),*> #name<#(#args),*>
        #where_tokens
        {
            /// 构造序列容器子机。
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #provider_param
                #child_provider_param
                #factory_param
            ) -> Self {
                Self {
                    config_: config,
                    #factory_init
                    #child_provider_init
                    #provider_init
                    child_: ::core::option::Option::None,
                    child_started_: false,
                    buffer_: ::core::option::Option::None,
                    done_: ::core::option::Option::None,
                }
            }

            /// 创建下一个元素子机并把其 `start()` 投影成 `NeedElemOrEnd`。
            fn __denco_begin_next_(
                &mut self,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                let __child = #child_expr;
                let __action = ::abs_denco::message::TrMessageDecoder::start(&__child);
                self.child_ = ::core::option::Option::Some(__child);
                self.child_started_ = false;
                #elem_or_end
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageDecoder for #name<#(#args),*>
        #where_tokens
        {
            type Output = #container_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                ::abs_denco::message::DecodeAction::NeedSeqBegin
            }

            fn on_event(
                &mut self,
                event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                if self.done_.is_some() {
                    return ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    );
                }
                if self.buffer_.is_none() {
                    let ::abs_denco::message::TokenEvent::SeqBegin { .. } = event else {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    };
                    self.buffer_ = ::core::option::Option::Some(#buffer_new);
                    return self.__denco_begin_next_();
                }
                if !self.child_started_ {
                    if matches!(event, ::abs_denco::message::TokenEvent::SeqEnd) {
                        self.child_ = ::core::option::Option::None;
                        let Some(__buffer) = self.buffer_.take() else {
                            return ::core::result::Result::Err(
                                ::abs_denco::message::TrMessageError::UnexpectedToken,
                            );
                        };
                        self.done_ = ::core::option::Option::Some(__buffer);
                        return ::core::result::Result::Ok(
                            ::abs_denco::message::DecodeAction::Done,
                        );
                    }
                    #null_branch
                }
                let __action = match self.child_.as_mut() {
                    ::core::option::Option::Some(__child) => {
                        ::abs_denco::message::TrMessageDecoder::on_event(__child, event)?
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                self.child_started_ = true;
                if !matches!(__action, ::abs_denco::message::DecodeAction::Done) {
                    return ::core::result::Result::Ok(__action);
                }
                let __output = match self.child_.take() {
                    ::core::option::Option::Some(__child) => {
                        match ::abs_denco::message::TrMessageDecoder::finish(__child) {
                            ::core::result::Result::Ok(__output) => __output,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                let Some(__buffer) = self.buffer_.as_mut() else {
                    return ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    );
                };
                let __value = #value_expr;
                #push_value
                self.__denco_begin_next_()
            }

            fn finish(self) -> ::core::result::Result<Self::Output, Self> {
                match self.done_ {
                    ::core::option::Option::Some(__done) => {
                        ::core::result::Result::Ok(__done)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }
    };
    definitions.push(definition);
    Ok(DecMachineTokens {
        definitions_: definitions,
        ident_: name,
        args_: args,
        generics_: generics,
        provider_ty_: provider_field.as_ref().map(|_| provider_ty),
        child_provider_ty_: child_child_provider_ty,
        factory_ty_: child_factory_ty,
        provider_index_: provider.index_,
        child_provider_index_: child_provider_index,
        predicates_: predicates,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 借用切片容器子机（batch 3 `borrowed_slice`）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成借用切片子机（`&'l [T]` / `&'l mut [T]` / `&'l [Inner]` / `&'l mut [Inner]`）。
///
/// 解码侧累积 `Vec<E::Output, A>`，`SeqEnd` 时 `into_boxed_slice()` →
/// `Box::leak` 得到 `&'l [E::Output]`（可变时 `&'l mut ...`），语义与 P3-4 的
/// 旧扁平实现完全一致（每字段一份独立 arena 分配、不回收）。`A: 'l` 与
/// `E::Output: 'l` 约束保证 leak 出来的切片活不过 arena 句柄；字段位置
/// `Option<&'l [T]>` 由父机 `or_null()` 适配，元素位置 `Option` 已被 schema
/// 拒绝，故本机不生成 null 分支。
fn emit_dec_slice_machine_(
    mutable: bool,
    _node: &Node,
    elem: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &DecMachineCtx<'_>,
) -> Result<DecMachineTokens> {
    if elem.site_.optional_ {
        return Err(Error::new_spanned(
            decl_ty,
            "借用切片的元素位置不接受显式 null（schema 应已拒绝）",
        ));
    }
    let slice_lifetime = schema_::borrowed_slice_ty_parts_(decl_ty)
        .map(|(lifetime, _)| lifetime.clone())
        .ok_or_else(|| {
            Error::new_spanned(
                decl_ty,
                "借用切片子机需要命名生命周期（schema 应已拒绝匿名生命周期）",
            )
        })?;
    let elem_decl_ty = schema_::borrowed_slice_elem_ty_(decl_ty);
    // 借用切片的累积缓冲用类型声明里唯一的 allocator 参数（arena handle）；
    // 旧扁平路径同样由 `borrowed_allocator_kind_` 求值。
    let allocator = ctx.alloc_ctx_.borrowed_allocator_kind_().ok_or_else(|| {
        Error::new_spanned(
            decl_ty,
            "含借用切片的类型必须恰好 1 个 allocator 参数作为 arena handle；schema 应已拒绝",
        )
    })?;
    let alloc_ty = allocator.type_tokens_();
    let alloc_expr = allocator.alloc_value_self_();
    let provider = ProviderSpec::from_allocator_(&allocator);
    let provider_ty = provider.type_tokens_();
    let provider_field = provider.field_tokens_(ctx)?;
    let mut definitions: Vec<TokenStream2> = Vec::new();
    // 生命周期先声明：`&'l [Inner<'a, A>]` 的 `'l` 与元素里的 `'a` 都要进机器
    // 泛型（`lifetimes_of_ty_` 按声明类型扫描，保序去重）。
    let mut generics: Vec<TokenStream2> = lifetimes_of_ty_(decl_ty);
    for decl in provider.generic_decls_(ctx)? {
        generics.push(decl);
    }
    // 元素子机：用户类型复用父 parser 泛型（`__BU{n}` / `__BUF{n}`）；其它形态
    // 递归生成具体机器（leaf 元素机或更内层容器机）。
    struct ChildPlan {
        ty_: TokenStream2,
        output_ty_: TokenStream2,
        factory_ty_: Option<TokenStream2>,
        child_provider_ty_: Option<TokenStream2>,
        child_provider_index_: Option<usize>,
        ctor_: TokenStream2,
        user_: bool,
    }
    let mut child_predicates: Vec<TokenStream2> = Vec::new();
    let child = if matches!(elem.wire_, Wire::User) {
        let pair_ordinal = *ordinal;
        *ordinal += 1usize;
        let (child_ident, factory_ident) = match ctx.user_pair_names_ {
            Some((child_ident, factory_ident)) => (child_ident.clone(), factory_ident.clone()),
            None => (
                format_ident!("__MC{}", pair_ordinal),
                format_ident!("__MF{}", pair_ordinal),
            ),
        };
        let child_provider_ty = user_child_provider_ty_(&elem_decl_ty, ctx)?;
        generics.push(quote! {
            #child_ident: ::abs_denco::message::TrMessageDecoder<Output = #elem_decl_ty>
        });
        generics.push(quote! {
            #factory_ident: ::core::ops::Fn(
                &#child_provider_ty,
                &::abs_denco::message::MessageConfig,
            ) -> #child_ident
                + ::core::marker::Copy
        });
        ChildPlan {
            output_ty_: quote! { #elem_decl_ty },
            ty_: quote! { #child_ident },
            factory_ty_: Some(quote! { #factory_ident }),
            child_provider_ty_: user_child_provider_option_(&child_provider_ty),
            child_provider_index_: child_provider_index_(&elem_decl_ty, ctx)?,
            ctor_: quote! {},
            user_: true,
        }
    } else {
        let child = emit_dec_machines_(elem, &elem_decl_ty, ordinal, ctx)?;
        definitions.extend(child.definitions_.iter().cloned());
        for decl in child.generics_.iter() {
            generics.push(decl.clone());
        }
        child_predicates.extend(child.predicates_.iter().cloned());
        let child_ty = child.machine_ty_tokens_();
        let child_provider_expr = if child.needs_provider_() {
            let field = provider_field
                .as_ref()
                .map(|(field, _)| field)
                .ok_or_else(|| {
                    Error::new(
                        zyn::proc_macro2::Span::call_site(),
                        "内部错误：借用切片元素子机需要 provider 但父机未收集到 provider",
                    )
                })?
                .clone();
            quote! { self.#field.clone() }
        } else {
            quote! { () }
        };
        let child_child_provider_expr = if child.needs_child_provider_() {
            quote! { self.__child_provider_.clone() }
        } else {
            quote! { () }
        };
        let child_factory_expr = if child.needs_factory_() {
            quote! { self.__factory_ }
        } else {
            quote! { () }
        };
        let ctor = child.ctor_call_(
            &quote! { self.config_.clone() },
            &child_provider_expr,
            &child_child_provider_expr,
            &child_factory_expr,
        );
        ChildPlan {
            output_ty_: quote! { #elem_decl_ty },
            ty_: child_ty,
            factory_ty_: child.factory_ty_.clone(),
            child_provider_ty_: child.child_provider_ty_.clone(),
            child_provider_index_: child.child_provider_index_,
            ctor_: ctor,
            user_: false,
        }
    };
    let child_ty = child.ty_.clone();
    let child_output_ty = child.output_ty_.clone();
    let child_factory_ty = child.factory_ty_.clone();
    let child_child_provider_ty = child.child_provider_ty_.clone();
    let child_is_user = child.user_;
    let child_provider_index = child.child_provider_index_;
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    let buffer_ty = quote! { ::abs_denco::allocator::Vec<#child_output_ty, #alloc_ty> };
    let buffer_new = quote! { ::abs_denco::allocator::Vec::new_in(#alloc_expr) };
    let child_ctor = child.ctor_.clone();
    let child_expr = if child_is_user {
        let child_provider_expr = child_child_provider_ty
            .as_ref()
            .map(|_| quote! { &self.__child_provider_ })
            .unwrap_or_else(|| quote! { &() });
        quote! { (self.__factory_)(#child_provider_expr, &self.config_) }
    } else {
        child_ctor
    };
    let elem_or_end = proj_elem_or_end_expr_(false);
    // leak 后的目标类型：`&'l mut [E::Output]`（共享形态再由 `&*` 降级）。
    let leaked_ty = quote! { &#slice_lifetime mut [#child_output_ty] };
    let output_expr = if mutable {
        quote! { __leaked }
    } else {
        quote! { &*__leaked }
    };
    let finalize = quote! {
        /// 收尾：把累积缓冲变成 `&'l [T]` / `&'l mut [T]`（`Box::leak` arena 语义）。
        fn __denco_finish_slice_(
            &mut self,
        ) -> ::core::result::Result<
            ::abs_denco::message::DecodeAction,
            ::abs_denco::message::TrMessageError,
        > {
            let ::core::option::Option::Some(__buffer) = self.buffer_.take() else {
                return ::core::result::Result::Err(
                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                );
            };
            let __boxed: ::abs_denco::allocator::Box<[#child_output_ty], #alloc_ty> =
                __buffer.into_boxed_slice();
            let __leaked: #leaked_ty = ::abs_denco::allocator::Box::leak(__boxed);
            let __output: #decl_ty = #output_expr;
            self.done_ = ::core::option::Option::Some(__output);
            ::core::result::Result::Ok(::abs_denco::message::DecodeAction::Done)
        }
    };
    // `Box::leak` 要求 `A: 'l`，`Box<[E::Output], A>: 'l` 还要求
    // `E::Output: 'l`（与旧扁平路径的 `borrowed_elem_bounds` 等价）；再加上
    // 递归子机 impl 需要的额外谓词（集合元素 `Ord` 等）。
    let mut predicates: Vec<TokenStream2> = vec![
        quote! { #alloc_ty: #slice_lifetime },
        quote! { #elem_decl_ty: #slice_lifetime },
    ];
    predicates.extend(child_predicates.iter().cloned());
    let where_tokens = quote! { where #(#predicates),* };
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
    let child_provider_field = child_child_provider_ty
        .as_ref()
        .map(|ty| quote! { __child_provider_: #ty, });
    let child_provider_param = match &child_child_provider_ty {
        Some(ty) => quote! { child_provider: #ty, },
        None => quote! { _child_provider: (), },
    };
    let child_provider_init = child_child_provider_ty
        .as_ref()
        .map(|_| quote! { __child_provider_: child_provider, });
    let provider_field_decl = provider_field
        .as_ref()
        .map(|(field, ty)| quote! { #field: #ty, });
    let provider_param = match &provider_field {
        Some((_, ty)) => quote! { provider: #ty, },
        None => quote! { _provider: (), },
    };
    let provider_init = provider_field
        .as_ref()
        .map(|(field, _)| quote! { #field: provider, });
    let tag_width = &ctx.tag_width_;
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = dec_machine_name_(ctx, ordinal_value, "_Slice");
    let definition = quote! {
        /// denco 内部：借用切片解码子机（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*> {
            config_: ::abs_denco::message::MessageConfig,
            #factory_field
            #child_provider_field
            #provider_field_decl
            child_: ::core::option::Option<#child_ty>,
            child_started_: bool,
            buffer_: ::core::option::Option<#buffer_ty>,
            done_: ::core::option::Option<#decl_ty>,
        }

        impl<#(#generics),*> #name<#(#args),*>
        #where_tokens
        {
            /// 构造借用切片子机。
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #provider_param
                #child_provider_param
                #factory_param
            ) -> Self {
                Self {
                    config_: config,
                    #factory_init
                    #child_provider_init
                    #provider_init
                    child_: ::core::option::Option::None,
                    child_started_: false,
                    buffer_: ::core::option::Option::None,
                    done_: ::core::option::Option::None,
                }
            }

            /// 创建下一个元素子机并把其 `start()` 投影成 `NeedElemOrEnd`。
            fn __denco_begin_next_(
                &mut self,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                let __child = #child_expr;
                let __action = ::abs_denco::message::TrMessageDecoder::start(&__child);
                self.child_ = ::core::option::Option::Some(__child);
                self.child_started_ = false;
                #elem_or_end
            }

            #finalize
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageDecoder for #name<#(#args),*>
        #where_tokens
        {
            type Output = #decl_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                ::abs_denco::message::DecodeAction::NeedSeqBegin
            }

            fn on_event(
                &mut self,
                event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                if self.done_.is_some() {
                    return ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    );
                }
                if self.buffer_.is_none() {
                    let ::abs_denco::message::TokenEvent::SeqBegin { .. } = event else {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    };
                    self.buffer_ =
                        ::core::option::Option::Some(#buffer_new);
                    return self.__denco_begin_next_();
                }
                if !self.child_started_
                    && matches!(event, ::abs_denco::message::TokenEvent::SeqEnd)
                {
                    // 子机刚 start、尚未消费事件：`SeqEnd` 是本切片自己的结束。
                    self.child_ = ::core::option::Option::None;
                    return self.__denco_finish_slice_();
                }
                let __action = match self.child_.as_mut() {
                    ::core::option::Option::Some(__child) => {
                        ::abs_denco::message::TrMessageDecoder::on_event(__child, event)?
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                self.child_started_ = true;
                if !matches!(__action, ::abs_denco::message::DecodeAction::Done) {
                    return ::core::result::Result::Ok(__action);
                }
                let __output = match self.child_.take() {
                    ::core::option::Option::Some(__child) => {
                        match ::abs_denco::message::TrMessageDecoder::finish(__child) {
                            ::core::result::Result::Ok(__output) => __output,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                let Some(__buffer) = self.buffer_.as_mut() else {
                    return ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    );
                };
                __buffer.push(__output);
                self.__denco_begin_next_()
            }

            fn finish(self) -> ::core::result::Result<Self::Output, Self> {
                match self.done_ {
                    ::core::option::Option::Some(__done) => {
                        ::core::result::Result::Ok(__done)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }
    };
    definitions.push(definition);
    Ok(DecMachineTokens {
        definitions_: definitions,
        ident_: name,
        args_: args,
        generics_: generics,
        provider_ty_: provider_field.as_ref().map(|_| provider_ty),
        child_provider_ty_: child_child_provider_ty,
        factory_ty_: child_factory_ty,
        provider_index_: provider.index_,
        child_provider_index_: child_provider_index,
        predicates_: predicates,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 自由 map 容器子机（batch 4 公共前置；value 可以是任意子容器）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成自由 map 解码子机（`BTreeMap<K, V>` / `HashMap<K, V>`）。
///
/// 状态机：`NeedMapBegin` → 分配 map + `NeedEntryOrEnd{key}`；key 事件
/// （`Value{kind == key}`）落 key 槽并把 `value` 位置的子机 `start()` 动作原样
/// 交给 token 层（leaf value 是 `NeedValue`，内联序列 value 是 `NeedSeqBegin`）；
/// value 子机 `Done` 后插入 entry 并回到 `NeedEntryOrEnd`；`MapEnd` 收尾。
/// value 位置的 `Option` 由 schema 拒绝（batch 4/5 范围内不出现），故不生成
/// null 分支（字段位置 `Option<map>` 由父机 `or_null()` 处理）。
fn emit_dec_map_machine_(
    container: MapContainerKind,
    node: &Node,
    key: &Node,
    value: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &DecMachineCtx<'_>,
) -> Result<DecMachineTokens> {
    // key 形状：内置叶子，或由 `TrMapKey` / `TrDecode` 声明的叶子形状用户类型。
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
    if value.site_.optional_ {
        return Err(Error::new_spanned(
            decl_ty,
            "解码子机暂未覆盖 map value 位置的 Option（schema 在当前批次仍拒绝）",
        ));
    }
    let key_ty = schema_::map_key_ty_(decl_ty);
    let value_ty = schema_::map_value_ty_(decl_ty);
    let provider = ProviderSpec::collect_(node, decl_ty, ctx)?;
    let provider_ty = provider.type_tokens_();
    let provider_field = provider.field_tokens_(ctx)?;
    let mut definitions: Vec<TokenStream2> = Vec::new();
    let mut generics: Vec<TokenStream2> = Vec::new();
    for decl in provider.generic_decls_(ctx)? {
        generics.push(decl);
    }
    // value 子机：用户类型（`BTreeMap<K, Inner>`）复用父 parser 泛型；其它形态
    // （leaf / 内联序列）递归生成具体机器。与序列机的元素分支同形（batch 5）。
    struct ChildPlan {
        ty_: TokenStream2,
        output_ty_: TokenStream2,
        factory_ty_: Option<TokenStream2>,
        child_provider_ty_: Option<TokenStream2>,
        child_provider_index_: Option<usize>,
        ctor_: TokenStream2,
        user_: bool,
    }
    let mut child_predicates: Vec<TokenStream2> = Vec::new();
    let child = if matches!(value.wire_, Wire::User) {
        let pair_ordinal = *ordinal;
        *ordinal += 1usize;
        let (child_ident, factory_ident) = match ctx.user_pair_names_ {
            Some((child_ident, factory_ident)) => (child_ident.clone(), factory_ident.clone()),
            None => (
                format_ident!("__MC{}", pair_ordinal),
                format_ident!("__MF{}", pair_ordinal),
            ),
        };
        let child_provider_ty = user_child_provider_ty_(&value_ty, ctx)?;
        for lifetime in lifetimes_of_ty_(&value_ty) {
            generics.push(lifetime);
        }
        generics.push(quote! {
            #child_ident: ::abs_denco::message::TrMessageDecoder<Output = #value_ty>
        });
        generics.push(quote! {
            #factory_ident: ::core::ops::Fn(
                &#child_provider_ty,
                &::abs_denco::message::MessageConfig,
            ) -> #child_ident
                + ::core::marker::Copy
        });
        ChildPlan {
            output_ty_: quote! { #value_ty },
            ty_: quote! { #child_ident },
            factory_ty_: Some(quote! { #factory_ident }),
            child_provider_ty_: user_child_provider_option_(&child_provider_ty),
            child_provider_index_: child_provider_index_(&value_ty, ctx)?,
            ctor_: quote! {},
            user_: true,
        }
    } else {
        let child = emit_dec_machines_(value, &value_ty, ordinal, ctx)?;
        definitions.extend(child.definitions_.iter().cloned());
        for decl in child.generics_.iter() {
            generics.push(decl.clone());
        }
        child_predicates.extend(child.predicates_.iter().cloned());
        let child_ty = child.machine_ty_tokens_();
        let child_provider_expr = if child.needs_provider_() {
            let field = provider_field
                .as_ref()
                .map(|(field, _)| field)
                .ok_or_else(|| {
                    Error::new(
                        zyn::proc_macro2::Span::call_site(),
                        "内部错误：map value 子机需要 provider 但父机未收集到 provider",
                    )
                })?
                .clone();
            quote! { self.#field.clone() }
        } else {
            quote! { () }
        };
        let child_child_provider_expr = if child.needs_child_provider_() {
            quote! { self.__child_provider_.clone() }
        } else {
            quote! { () }
        };
        let child_factory_expr = if child.needs_factory_() {
            quote! { self.__factory_ }
        } else {
            quote! { () }
        };
        let ctor = child.ctor_call_(
            &quote! { self.config_.clone() },
            &child_provider_expr,
            &child_child_provider_expr,
            &child_factory_expr,
        );
        ChildPlan {
            output_ty_: quote! { #value_ty },
            ty_: child_ty,
            factory_ty_: child.factory_ty_.clone(),
            child_provider_ty_: child.child_provider_ty_.clone(),
            child_provider_index_: child_provider_index_for_machine_(&child),
            ctor_: ctor,
            user_: false,
        }
    };
    let child_ty = child.ty_.clone();
    let child_output_ty = child.output_ty_.clone();
    let child_factory_ty = child.factory_ty_.clone();
    let child_child_provider_ty = child.child_provider_ty_.clone();
    let child_is_user = child.user_;
    let child_provider_index = child.child_provider_index_;
    // value 子机在父机 `on_event` 内的构造表达式。
    let child_expr = if child_is_user {
        let provider_expr = if child_child_provider_ty.is_some() {
            quote! { &self.__child_provider_ }
        } else {
            quote! { &() }
        };
        quote! { (self.__factory_)(#provider_expr, &self.config_) }
    } else {
        child.ctor_.clone()
    };
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    let path = container.path_tokens_();
    let hasher = match &node.wire_ {
        Wire::Map { hasher, .. } => hasher.clone(),
        _ => None,
    };
    let map_ty = match container {
        MapContainerKind::BTreeMap => match &node.site_.alloc_ {
            AllocatorKind::None => quote! { #path<#key_ty, #child_output_ty> },
            kind => {
                let alloc_ty = kind.type_tokens_();
                quote! { #path<#key_ty, #child_output_ty, #alloc_ty> }
            }
        },
        MapContainerKind::HashMap => match (&hasher, &node.site_.alloc_) {
            (None, AllocatorKind::None) => quote! { #path<#key_ty, #child_output_ty> },
            (Some(hasher), AllocatorKind::None) => {
                quote! { #path<#key_ty, #child_output_ty, #hasher> }
            }
            (Some(hasher), kind) => {
                let alloc_ty = kind.type_tokens_();
                quote! { #path<#key_ty, #child_output_ty, #hasher, #alloc_ty> }
            }
            (None, kind) => {
                let alloc_ty = kind.type_tokens_();
                quote! {
                    #path<
                        #key_ty,
                        #child_output_ty,
                        ::std::hash::RandomState,
                        #alloc_ty,
                    >
                }
            }
        },
    };
    let map_new = container.new_expr_(&node.site_.alloc_, hasher.as_ref());
    let insert = container.insert_stmt_(quote! { __map }, quote! { __key }, quote! { __value });
    let key_slot = format_ident!("key_");
    let mut key_predicates: Vec<TokenStream2> = Vec::new();
    let (key_check, key_store, key_action) = match key_leaf {
        Some(key_kind) => {
            let store = build_leaf_store_(
                key_kind,
                &key_slot,
                false,
                &AllocatorKind::None,
                &key_ty,
                ctx.alloc_ctx_,
            );
            let tokens = key_kind.token_kind();
            (
                quote! {
                    if kind != #tokens {
                        return ::core::result::Result::Err(
                            TrMessageError::WrongType,
                        );
                    }
                },
                store,
                quote! {
                    ::abs_denco::message::DecodeAction::NeedEntryOrEnd {
                        key: ::abs_denco::message::ElemKind::Value(#tokens),
                    }
                },
            )
        }
        None => {
            // 用户 key：候选 kind 由 `TrMapKey::KINDS` 声明，key 子机由
            // `TrDecode` 构造（手写 codec 的类型同样适用）。key 只占一个叶子
            // token，因此可以在 key 事件内当场解完。
            let indices = ctx.alloc_ctx_.child_provider_indices_(&key_ty);
            let (alloc_ty, ctx_expr) = match indices.as_slice() {
                [] => (
                    quote! { ::abs_denco::allocator::Global },
                    quote! {
                        ::abs_denco::message::DecodeCtx::value(
                            self.config_,
                            ::abs_denco::allocator::Global,
                        )
                    },
                ),
                [index] => {
                    let alloc = allocator_param_ident_(*index, ctx)?;
                    let provider = schema_::provider_field_ident_(*index);
                    (
                        quote! { #alloc },
                        quote! {
                            ::abs_denco::message::DecodeCtx::new(
                                self.config_,
                                self.#provider.clone(),
                            )
                        },
                    )
                }
                _ => {
                    return Err(Error::new_spanned(
                        &key_ty,
                        "denco derive 暂不支持带 ≥2 个 allocator 实参的用户 map key",
                    ));
                }
            };
            key_predicates.push(quote! {
                #key_ty: ::abs_denco::message::TrMapKey
            });
            key_predicates.push(quote! {
                #key_ty: ::abs_denco::message::TrDecode<Alloc = #alloc_ty>
            });
            (
                quote! {
                    if !<#key_ty as ::abs_denco::message::TrMapKey>::KINDS.contains(kind)
                    {
                        return ::core::result::Result::Err(
                            TrMessageError::WrongType,
                        );
                    }
                },
                quote! {
                    let mut __key_decoder =
                        <#key_ty as ::abs_denco::message::TrDecode>::decoder_with_ctx(
                            #ctx_expr,
                        );
                    let __key_action = ::abs_denco::message::TrMessageDecoder::on_event(
                        &mut __key_decoder,
                        ::abs_denco::message::TokenEvent::Value { kind, value },
                    )?;
                    if !matches!(
                        __key_action,
                        ::abs_denco::message::DecodeAction::Done
                    ) {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                    let __key = match ::abs_denco::message::TrMessageDecoder::finish(
                        __key_decoder,
                    ) {
                        ::core::result::Result::Ok(__key) => __key,
                        ::core::result::Result::Err(_) => {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        }
                    };
                    self.#key_slot = ::core::option::Option::Some(__key);
                },
                quote! {
                    ::abs_denco::message::DecodeAction::NeedEntryOrEnd {
                        key: ::abs_denco::message::ElemKind::ValueOneOf(
                            <#key_ty as ::abs_denco::message::TrMapKey>::KINDS,
                        ),
                    }
                },
            )
        }
    };
    let mut predicates: Vec<TokenStream2> = Vec::new();
    predicates.extend(key_predicates.iter().cloned());
    match container {
        MapContainerKind::BTreeMap => {
            predicates.push(quote! { #key_ty: ::core::cmp::Ord });
            // allocator-aware `new_in` 要求 `A: AllocatorClone`；该约束只在
            // map 真正带显式 allocator 时出现，用户 crate 也必须为此启用
            // nightly `allocator_ext`（否则 BTreeMap 本身无法使用显式 allocator）。
            match &node.site_.alloc_ {
                AllocatorKind::Param { ident, .. } => {
                    predicates.push(quote! { #ident: ::core::alloc::AllocatorClone });
                }
                AllocatorKind::Concrete(ty) => {
                    predicates.push(quote! {
                        #ty: ::core::alloc::AllocatorClone + ::core::default::Default
                    });
                }
                AllocatorKind::None => {}
            }
        }
        MapContainerKind::HashMap => {
            predicates.push(quote! { #key_ty: ::core::cmp::Eq + ::core::hash::Hash });
            if let Some(hasher) = &hasher {
                predicates.push(quote! {
                    #hasher: ::core::default::Default + ::core::hash::BuildHasher
                });
            }
            if let AllocatorKind::Concrete(ty) = &node.site_.alloc_ {
                predicates.push(quote! {
                    #ty: ::core::alloc::Allocator + ::core::default::Default
                });
            }
        }
    }
    predicates.extend(child_predicates.iter().cloned());
    let where_tokens = if predicates.is_empty() {
        quote! {}
    } else {
        quote! { where #(#predicates),* }
    };
    let tag_width = &ctx.tag_width_;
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
    let child_provider_field = child_child_provider_ty
        .as_ref()
        .map(|ty| quote! { __child_provider_: #ty, });
    let child_provider_param = match &child_child_provider_ty {
        Some(ty) => quote! { child_provider: #ty, },
        None => quote! { _child_provider: (), },
    };
    let child_provider_init = child_child_provider_ty
        .as_ref()
        .map(|_| quote! { __child_provider_: child_provider, });
    let provider_field_decl = provider_field
        .as_ref()
        .map(|(field, ty)| quote! { #field: #ty, });
    let provider_param = match &provider_field {
        Some((_, ty)) => quote! { provider: #ty, },
        None => quote! { _provider: (), },
    };
    let provider_init = provider_field
        .as_ref()
        .map(|(field, _)| quote! { #field: provider, });
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = dec_machine_name_(ctx, ordinal_value, "_Map");
    let definition = quote! {
        /// denco 内部：自由 map 解码子机（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*> #where_tokens {
            config_: ::abs_denco::message::MessageConfig,
            #factory_field
            #child_provider_field
            #provider_field_decl
            key_: ::core::option::Option<#key_ty>,
            child_: ::core::option::Option<#child_ty>,
            buffer_: ::core::option::Option<#map_ty>,
            done_: ::core::option::Option<#map_ty>,
        }

        impl<#(#generics),*> #name<#(#args),*>
        #where_tokens
        {
            /// 构造自由 map 子机。
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #provider_param
                #child_provider_param
                #factory_param
            ) -> Self {
                Self {
                    config_: config,
                    #factory_init
                    #child_provider_init
                    #provider_init
                    key_: ::core::option::Option::None,
                    child_: ::core::option::Option::None,
                    buffer_: ::core::option::Option::None,
                    done_: ::core::option::Option::None,
                }
            }

            /// entry 位置动作：请求下一个 key 或结束。
            fn __denco_entry_or_end_(
            ) -> ::abs_denco::message::DecodeAction {
                #key_action
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageDecoder for #name<#(#args),*>
        #where_tokens
        {
            type Output = #map_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                ::abs_denco::message::DecodeAction::NeedMapBegin
            }

            fn on_event(
                &mut self,
                event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                use ::abs_denco::message::TrMessageError;
                if self.done_.is_some() {
                    return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
                }
                if self.buffer_.is_none() {
                    let ::abs_denco::message::TokenEvent::MapBegin { .. } = event else {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    };
                    self.buffer_ = ::core::option::Option::Some(#map_new);
                    return ::core::result::Result::Ok(Self::__denco_entry_or_end_());
                }
                if self.child_.is_none() {
                    if matches!(event, ::abs_denco::message::TokenEvent::MapEnd) {
                        let ::core::option::Option::Some(__buffer) = self.buffer_.take()
                        else {
                            return ::core::result::Result::Err(
                                TrMessageError::UnexpectedToken,
                            );
                        };
                        self.done_ = ::core::option::Option::Some(__buffer);
                        return ::core::result::Result::Ok(
                            ::abs_denco::message::DecodeAction::Done,
                        );
                    }
                    let ::abs_denco::message::TokenEvent::Value { kind, value } = event
                    else {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    };
                    #key_check
                    #key_store
                    let __child = #child_expr;
                    let __action =
                        ::abs_denco::message::TrMessageDecoder::start(&__child);
                    self.child_ = ::core::option::Option::Some(__child);
                    return ::core::result::Result::Ok(__action);
                }
                let __action = match self.child_.as_mut() {
                    ::core::option::Option::Some(__child) => {
                        ::abs_denco::message::TrMessageDecoder::on_event(__child, event)?
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                if !matches!(__action, ::abs_denco::message::DecodeAction::Done) {
                    return ::core::result::Result::Ok(__action);
                }
                let __value = match self.child_.take() {
                    ::core::option::Option::Some(__child) => {
                        match ::abs_denco::message::TrMessageDecoder::finish(__child) {
                            ::core::result::Result::Ok(__output) => __output,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            TrMessageError::UnexpectedToken,
                        );
                    }
                };
                let ::core::option::Option::Some(__key) = self.key_.take() else {
                    return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
                };
                let ::core::option::Option::Some(__map) = self.buffer_.as_mut() else {
                    return ::core::result::Result::Err(TrMessageError::UnexpectedToken);
                };
                #insert
                ::core::result::Result::Ok(Self::__denco_entry_or_end_())
            }

            fn finish(self) -> ::core::result::Result<Self::Output, Self> {
                match self.done_ {
                    ::core::option::Option::Some(__done) => {
                        ::core::result::Result::Ok(__done)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }
    };
    definitions.push(definition);
    Ok(DecMachineTokens {
        definitions_: definitions,
        ident_: name,
        args_: args,
        generics_: generics,
        provider_ty_: provider_field.as_ref().map(|_| provider_ty),
        child_provider_ty_: child_child_provider_ty,
        factory_ty_: child_factory_ty,
        provider_index_: provider.index_,
        child_provider_index_: child_provider_index,
        predicates_: predicates,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 借用 leaf 子机（batch 6 `array_wrapper`：`&'l str` / `&'l [u8]` / `&'l mut [u8]`）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 取引用类型声明里的命名生命周期（`&'l str` → `'l`）。
fn borrowed_lifetime_of_(ty: &Type) -> Option<zyn::syn::Lifetime> {
    match strip_option_ty_(ty) {
        Type::Reference(reference) => reference.lifetime.clone(),
        _ => None,
    }
}

/// 生成借用 leaf 子机（`&'l str` / `&'l [u8]` / `&'l mut [u8]`）。
///
/// 借用 leaf 是**即时拷贝叶子**而不是容器：`start()` 请求 `NeedValue{kind}`，
/// 收到值后用既有安全 helper（`copy_str_in` / `copy_bytes_in` /
/// `copy_slice_mut_in`）把载荷拷贝进 arena 并直接 `Done`。它只作为数组元素 /
/// 包装内部的子机被组合（顶层借用字段仍由父 parser 的旧扁平 arm 处理）。
fn emit_dec_borrowed_leaf_machine_(
    mutable: bool,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &DecMachineCtx<'_>,
) -> Result<DecMachineTokens> {
    let arena = ctx.alloc_ctx_.borrowed_allocator_kind_().ok_or_else(|| {
        Error::new_spanned(
            decl_ty,
            "借用 leaf 子机需要类型恰好声明 1 个 allocator 参数作为 arena handle；schema 应已拒绝",
        )
    })?;
    let lifetime = borrowed_lifetime_of_(decl_ty).ok_or_else(|| {
        Error::new_spanned(
            decl_ty,
            "借用 leaf 子机需要命名生命周期（schema 应已拒绝匿名生命周期）",
        )
    })?;
    let alloc_ty = arena.type_tokens_();
    let alloc_expr = arena.alloc_value_self_();
    let provider = ProviderSpec::from_allocator_(&arena);
    let provider_ty = provider.type_tokens_();
    let provider_field = provider.field_tokens_(ctx)?;
    let mut generics = lifetimes_of_ty_(decl_ty);
    for decl in provider.generic_decls_(ctx)? {
        generics.push(decl);
    }
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    let out_ty = decl_ty;
    let (token_kind, variant, value_expr) = match strip_option_ty_(decl_ty) {
        Type::Reference(reference) => match &*reference.elem {
            Type::Path(path) if path.path.is_ident("str") => (
                LeafKind::String.token_kind(),
                quote! { ::abs_denco::message::ValueRef::String },
                quote! { ::abs_denco::message::copy_str_in(__payload, #alloc_expr) },
            ),
            Type::Slice(_) => {
                let copy = if mutable {
                    quote! {
                        ::abs_denco::message::copy_slice_mut_in::<u8, _>(
                            __payload,
                            #alloc_expr,
                        )
                    }
                } else {
                    quote! { ::abs_denco::message::copy_bytes_in(__payload, #alloc_expr) }
                };
                (
                    LeafKind::Bytes.token_kind(),
                    quote! { ::abs_denco::message::ValueRef::Bytes },
                    copy,
                )
            }
            _ => {
                return Err(Error::new_spanned(
                    decl_ty,
                    "借用 leaf 子机只支持 `&'l str` / `&'l [u8]` / `&'l mut [u8]`",
                ));
            }
        },
        _ => {
            return Err(Error::new_spanned(
                decl_ty,
                "借用 leaf 子机只支持 `&'l str` / `&'l [u8]` / `&'l mut [u8]`",
            ));
        }
    };
    let provider_decl = provider_field
        .as_ref()
        .map(|(field, ty)| quote! { #field: #ty, });
    let provider_param = match &provider_field {
        Some((_, ty)) => quote! { provider: #ty, },
        None => quote! { _provider: (), },
    };
    let provider_init = provider_field
        .as_ref()
        .map(|(field, _)| quote! { #field: provider, });
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = dec_machine_name_(ctx, ordinal_value, "_BorrowedLeaf");
    let tag_width = &ctx.tag_width_;
    let definition = quote! {
        /// denco 内部：借用 leaf（即时拷贝）解码子机（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*> {
            value_: ::core::option::Option<#out_ty>,
            #provider_decl
            /// 占位：allocator 参数只出现在 impl 的 `A: 'l` 约束里，结构体字段
            /// 需要一次显式引用（否则报 E0392 unused type parameter）。
            marker_: ::core::marker::PhantomData<#alloc_ty>,
        }

        impl<#(#generics),*> #name<#(#args),*> {
            /// 构造借用 leaf 子机；后两个实参与容器子机签名保持一致。
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #provider_param
                _child_provider: (),
                _factory: (),
            ) -> Self {
                let _ = config;
                Self {
                    value_: ::core::option::Option::None,
                    #provider_init
                    marker_: ::core::marker::PhantomData,
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageDecoder for #name<#(#args),*>
        where
            #alloc_ty: #lifetime,
        {
            type Output = #out_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                ::abs_denco::message::DecodeAction::NeedValue { kind: #token_kind }
            }

            fn on_event(
                &mut self,
                event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                use ::abs_denco::message::TrMessageError;
                match event {
                    ::abs_denco::message::TokenEvent::Value { kind, value } => {
                        if kind != #token_kind {
                            return ::core::result::Result::Err(TrMessageError::WrongType);
                        }
                        let __payload = match value {
                            #variant(__payload) => __payload,
                            _ => {
                                return ::core::result::Result::Err(TrMessageError::WrongType);
                            }
                        };
                        self.value_ = ::core::option::Option::Some(#value_expr);
                        ::core::result::Result::Ok(::abs_denco::message::DecodeAction::Done)
                    }
                    _ => ::core::result::Result::Err(TrMessageError::UnexpectedToken),
                }
            }

            fn finish(self) -> ::core::result::Result<Self::Output, Self> {
                match self.value_ {
                    ::core::option::Option::Some(__value) => {
                        ::core::result::Result::Ok(__value)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }
    };
    Ok(DecMachineTokens {
        definitions_: vec![definition],
        ident_: name,
        args_: args,
        generics_: generics,
        provider_ty_: provider_field.as_ref().map(|_| provider_ty),
        child_provider_ty_: None,
        factory_ty_: None,
        provider_index_: provider.index_,
        child_provider_index_: None,
        predicates_: vec![quote! { #alloc_ty: #lifetime }],
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 定长数组 / owned 切片子机（batch 6）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 列表型容器（定长数组 / owned 切片）子机形态。
///
/// `OwnedSlice` 变体携带 [`AllocatorKind`]（可能含 `syn::Type`），比 `Array`
/// 大很多；变体数只有两个且只在宏展开期构造，允许大小差异（避免无意义的
/// `Box`）。
#[allow(clippy::large_enum_variant)]
enum ListKind {
    /// 定长数组 `[T; N]`：定长槽 + count 校验 + `array::from_fn` 装配。
    Array {
        /// 数组长度 `N`。
        len_: usize,
    },
    /// owned 切片 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>`：累积
    /// `Vec<T, A>` 后 `.into()`。
    OwnedSlice {
        /// 容器自身的 allocator（`AllocatorKind::None` 表示 `Global`）。
        allocator_: AllocatorKind,
    },
}

/// 生成定长数组 / owned 切片子机（元素是 leaf、借用 leaf 或用户类型子机）。
///
/// 两种形态共享“序列头 → 逐元素子机 → 收尾装配”的流程，差异只在：
/// - 数组：`SeqBegin.count` 必须恰为 `N`（否则 `CountMismatch`），槽是
///   `[Option<E>; N]`，`SeqEnd` 后用 `array::from_fn` 装配（leaf / 借用 leaf
///   元素保留旧路径的 `Default` 兜底，`&mut` 借用元素用 `unreachable!`）；
/// - owned 切片：不校验 count，累积 `Vec<E, A>`，`SeqEnd` 后 `.into()` 得到
///   声明的 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>`。
fn emit_dec_list_machine_(
    list_kind: ListKind,
    node: &Node,
    elem: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &DecMachineCtx<'_>,
) -> Result<DecMachineTokens> {
    let elem_decl_ty = match &list_kind {
        ListKind::Array { .. } => schema_::array_elem_decl_ty_(decl_ty),
        ListKind::OwnedSlice { .. } => schema_::owned_slice_parts_(decl_ty)
            .map(|(elem_ty, _)| elem_ty)
            .ok_or_else(|| {
                Error::new_spanned(
                    decl_ty,
                    "owned 切片子机需要 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>` 声明类型",
                )
            })?,
    };
    if elem.site_.optional_ {
        return Err(Error::new_spanned(
            decl_ty,
            "数组 / owned 切片的元素位置不接受显式 null（schema 应已拒绝）",
        ));
    }
    let is_user_elem = matches!(elem.wire_, Wire::User);
    let provider = ProviderSpec::collect_(node, decl_ty, ctx)?;
    let provider_ty = provider.type_tokens_();
    let provider_field = provider.field_tokens_(ctx)?;
    let mut definitions: Vec<TokenStream2> = Vec::new();
    let mut generics: Vec<TokenStream2> = Vec::new();
    struct ChildPlan {
        ty_: TokenStream2,
        output_ty_: TokenStream2,
        factory_ty_: Option<TokenStream2>,
        child_provider_ty_: Option<TokenStream2>,
        child_provider_index_: Option<usize>,
        ctor_: TokenStream2,
        user_: bool,
    }
    let mut child_predicates: Vec<TokenStream2> = Vec::new();
    let child = if is_user_elem {
        let pair_ordinal = *ordinal;
        *ordinal += 1usize;
        let (child_ident, factory_ident) = match ctx.user_pair_names_ {
            Some((child_ident, factory_ident)) => (child_ident.clone(), factory_ident.clone()),
            None => (
                format_ident!("__MC{}", pair_ordinal),
                format_ident!("__MF{}", pair_ordinal),
            ),
        };
        let child_provider_ty = user_child_provider_ty_(&elem_decl_ty, ctx)?;
        for lifetime in lifetimes_of_ty_(&elem_decl_ty) {
            generics.push(lifetime);
        }
        for decl in provider.generic_decls_(ctx)? {
            generics.push(decl);
        }
        generics.push(quote! {
            #child_ident: ::abs_denco::message::TrMessageDecoder<Output = #elem_decl_ty>
        });
        generics.push(quote! {
            #factory_ident: ::core::ops::Fn(
                &#child_provider_ty,
                &::abs_denco::message::MessageConfig,
            ) -> #child_ident
                + ::core::marker::Copy
        });
        ChildPlan {
            output_ty_: quote! {
                <#child_ident as ::abs_denco::message::TrMessageDecoder>::Output
            },
            ty_: quote! { #child_ident },
            factory_ty_: Some(quote! { #factory_ident }),
            child_provider_ty_: user_child_provider_option_(&child_provider_ty),
            child_provider_index_: child_provider_index_(&elem_decl_ty, ctx)?,
            ctor_: quote! {},
            user_: true,
        }
    } else {
        for decl in provider.generic_decls_(ctx)? {
            generics.push(decl);
        }
        let child = emit_dec_machines_(elem, &elem_decl_ty, ordinal, ctx)?;
        definitions.extend(child.definitions_.iter().cloned());
        for decl in child.generics_.iter() {
            generics.push(decl.clone());
        }
        child_predicates.extend(child.predicates_.iter().cloned());
        let child_ty = child.machine_ty_tokens_();
        let child_provider_expr = if child.needs_provider_() {
            let field = provider_field
                .as_ref()
                .map(|(field, _)| field)
                .ok_or_else(|| {
                    Error::new(
                        zyn::proc_macro2::Span::call_site(),
                        "内部错误：数组 / owned 切片元素子机需要 provider 但父机未收集到 provider",
                    )
                })?
                .clone();
            quote! { self.#field.clone() }
        } else {
            quote! { () }
        };
        let child_child_provider_expr = if child.needs_child_provider_() {
            quote! { self.__child_provider_.clone() }
        } else {
            quote! { () }
        };
        let child_factory_expr = if child.needs_factory_() {
            quote! { self.__factory_ }
        } else {
            quote! { () }
        };
        let ctor = child.ctor_call_(
            &quote! { self.config_.clone() },
            &child_provider_expr,
            &child_child_provider_expr,
            &child_factory_expr,
        );
        ChildPlan {
            output_ty_: quote! {
                <#child_ty as ::abs_denco::message::TrMessageDecoder>::Output
            },
            ty_: child_ty,
            factory_ty_: child.factory_ty_.clone(),
            child_provider_ty_: child.child_provider_ty_.clone(),
            child_provider_index_: child.child_provider_index_,
            ctor_: ctor,
            user_: false,
        }
    };
    let child_ty = child.ty_.clone();
    // 元素输出类型直接写**声明类型**（而不是 `<C as TrMessageDecoder>::Output`
    // 投影）：投影需要证明子机 impl 的额外谓词（如 `A: 'l`），会把谓词泄漏到
    // 父机/parser 的结构体定义（E0309）。叶子 / 借用 leaf / 用户类型的 Output
    // 都等于其声明类型，故等价。
    let child_output_ty: TokenStream2 = quote! { #elem_decl_ty };
    let child_factory_ty = child.factory_ty_.clone();
    let child_child_provider_ty = child.child_provider_ty_.clone();
    let child_is_user = child.user_;
    let child_provider_index = child.child_provider_index_;
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    let elem_or_end = proj_elem_or_end_expr_(false);
    // 子机在父机内的构造表达式。
    let child_ctor = child.ctor_.clone();
    let child_expr = if child_is_user {
        let child_provider_expr = child_child_provider_ty
            .as_ref()
            .map(|_| quote! { &self.__child_provider_ })
            .unwrap_or_else(|| quote! { &() });
        quote! { (self.__factory_)(#child_provider_expr, &self.config_) }
    } else {
        child_ctor
    };
    // 形态相关的字段 / 初始化 / 装配 tokens。
    let (len_lit, buffer_ty, buffer_new, place_value) = match &list_kind {
        ListKind::Array { len_ } => {
            let len_lit = zyn::proc_macro2::Literal::usize_unsuffixed(*len_);
            (
                Some(len_lit.clone()),
                quote! { [::core::option::Option<#child_output_ty>; #len_lit] },
                quote! { ::core::array::from_fn(|_| ::core::option::Option::None) },
                quote! {
                    let Some(__buffer) = self.buffer_.as_mut() else {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    };
                    let Some(__slot) = __buffer.get_mut(self.offset_) else {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    };
                    *__slot = ::core::option::Option::Some(__output);
                },
            )
        }
        ListKind::OwnedSlice { allocator_ } => {
            let alloc_ty = allocator_.type_tokens_();
            let alloc_expr = allocator_.alloc_value_self_();
            (
                None,
                quote! { ::abs_denco::allocator::Vec<#child_output_ty, #alloc_ty> },
                quote! { ::abs_denco::allocator::Vec::new_in(#alloc_expr) },
                quote! {
                    let Some(__buffer) = self.buffer_.as_mut() else {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    };
                    __buffer.push(__output);
                },
            )
        }
    };
    let count_binding = match &list_kind {
        ListKind::Array { .. } => quote! { count },
        ListKind::OwnedSlice { .. } => quote! { count: _ },
    };
    let count_check = match &len_lit {
        Some(len_lit) => quote! {
            if let ::core::option::Option::Some(__count) = count
                && __count != #len_lit
            {
                return ::core::result::Result::Err(
                    ::abs_denco::message::TrMessageError::CountMismatch,
                );
            }
        },
        None => quote! {},
    };
    let empty_seq_early = match &len_lit {
        Some(len_lit) => quote! {
            if #len_lit == 0usize {
                return ::core::result::Result::Ok(
                    ::abs_denco::message::DecodeAction::NeedSeqEnd,
                );
            }
        },
        None => quote! {},
    };
    let (started_decl, started_init, started_reset, started_set, seq_end_guard, advance) =
        match &list_kind {
            ListKind::Array { len_ } => {
                let len_lit = zyn::proc_macro2::Literal::usize_unsuffixed(*len_);
                (
                    quote! {},
                    quote! {},
                    quote! {},
                    quote! {},
                    quote! {
                        if matches!(event, ::abs_denco::message::TokenEvent::SeqEnd)
                            && self.child_.is_none()
                        {
                            return self.__denco_finish_list_();
                        }
                    },
                    quote! {
                        self.offset_ += 1usize;
                        if self.offset_ >= #len_lit {
                            self.child_ = ::core::option::Option::None;
                            return ::core::result::Result::Ok(
                                ::abs_denco::message::DecodeAction::NeedSeqEnd,
                            );
                        }
                        self.__denco_begin_next_()
                    },
                )
            }
            ListKind::OwnedSlice { .. } => (
                quote! { child_started_: bool, },
                quote! { child_started_: false, },
                quote! { self.child_started_ = false; },
                quote! { self.child_started_ = true; },
                quote! {
                    if matches!(event, ::abs_denco::message::TokenEvent::SeqEnd)
                        && !self.child_started_
                    {
                        self.child_ = ::core::option::Option::None;
                        return self.__denco_finish_list_();
                    }
                },
                quote! { self.__denco_begin_next_() },
            ),
        };
    let offset_decl = match &list_kind {
        ListKind::Array { .. } => quote! { offset_: usize, },
        ListKind::OwnedSlice { .. } => quote! {},
    };
    let offset_init = match &list_kind {
        ListKind::Array { .. } => quote! { offset_: 0usize, },
        ListKind::OwnedSlice { .. } => quote! {},
    };
    // 收尾装配。
    let finish_body = match &list_kind {
        ListKind::Array { .. } => {
            if is_user_elem {
                quote! {
                    let Some(mut __slots) = self.buffer_.take() else {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    };
                    let mut __vec: ::abs_denco::allocator::Vec<#child_output_ty> =
                        ::abs_denco::allocator::Vec::new();
                    for __item in __slots.iter_mut() {
                        match __item.take() {
                            ::core::option::Option::Some(__value) => __vec.push(__value),
                            ::core::option::Option::None => {
                                return ::core::result::Result::Err(
                                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                    }
                    let __output: #decl_ty =
                        match ::core::convert::TryInto::<#decl_ty>::try_into(__vec) {
                            ::core::result::Result::Ok(__array) => __array,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                                );
                            }
                        };
                    self.done_ = ::core::option::Option::Some(__output);
                    ::core::result::Result::Ok(::abs_denco::message::DecodeAction::Done)
                }
            } else {
                // `&mut [T]` 元素没有 `Default`：正常情况下每个位置都被填充，
                // 缺失只可能来自 token 层违约 ⇒ 与旧路径一致用 `unreachable!`。
                let empty_fallback = if matches!(
                    strip_option_ty_(&elem_decl_ty),
                    Type::Reference(reference) if reference.mutability.is_some()
                ) {
                    quote! { ::core::unreachable!("denco derive: 数组借用元素槽未填充") }
                } else {
                    quote! { ::core::default::Default::default() }
                };
                quote! {
                    let Some(mut __slots) = self.buffer_.take() else {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    };
                    let __output: #decl_ty = ::core::array::from_fn(|__i| {
                        match __slots[__i].take() {
                            ::core::option::Option::Some(__value) => __value,
                            ::core::option::Option::None => {
                                #empty_fallback
                            }
                        }
                    });
                    self.done_ = ::core::option::Option::Some(__output);
                    ::core::result::Result::Ok(::abs_denco::message::DecodeAction::Done)
                }
            }
        }
        ListKind::OwnedSlice { .. } => quote! {
            let Some(__buffer) = self.buffer_.take() else {
                return ::core::result::Result::Err(
                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                );
            };
            let __output: #decl_ty = __buffer.into();
            self.done_ = ::core::option::Option::Some(__output);
            ::core::result::Result::Ok(::abs_denco::message::DecodeAction::Done)
        },
    };
    // 具体 allocator 的缓冲构造需要 `Default`（与序列机一致）。
    let mut predicates: Vec<TokenStream2> = Vec::new();
    if let ListKind::OwnedSlice {
        allocator_: AllocatorKind::Concrete(_),
    } = &list_kind
    {
        let alloc_ty = match &list_kind {
            ListKind::OwnedSlice { allocator_ } => allocator_.type_tokens_(),
            ListKind::Array { .. } => quote! {},
        };
        predicates.push(quote! { #alloc_ty: ::core::default::Default });
    }
    predicates.extend(child_predicates.iter().cloned());
    let where_tokens = if predicates.is_empty() {
        quote! {}
    } else {
        quote! { where #(#predicates),* }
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
    let child_provider_field = child_child_provider_ty
        .as_ref()
        .map(|ty| quote! { __child_provider_: #ty, });
    let child_provider_param = match &child_child_provider_ty {
        Some(ty) => quote! { child_provider: #ty, },
        None => quote! { _child_provider: (), },
    };
    let child_provider_init = child_child_provider_ty
        .as_ref()
        .map(|_| quote! { __child_provider_: child_provider, });
    let provider_field_decl = provider_field
        .as_ref()
        .map(|(field, ty)| quote! { #field: #ty, });
    let provider_param = match &provider_field {
        Some((_, ty)) => quote! { provider: #ty, },
        None => quote! { _provider: (), },
    };
    let provider_init = provider_field
        .as_ref()
        .map(|(field, _)| quote! { #field: provider, });
    let tag_width = &ctx.tag_width_;
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = dec_machine_name_(ctx, ordinal_value, "_List");
    let definition = quote! {
        /// denco 内部：定长数组 / owned 切片解码子机（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*> {
            config_: ::abs_denco::message::MessageConfig,
            #factory_field
            #child_provider_field
            #provider_field_decl
            child_: ::core::option::Option<#child_ty>,
            #started_decl
            #offset_decl
            buffer_: ::core::option::Option<#buffer_ty>,
            done_: ::core::option::Option<#decl_ty>,
        }

        impl<#(#generics),*> #name<#(#args),*>
        #where_tokens
        {
            /// 构造列表型容器子机。
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #provider_param
                #child_provider_param
                #factory_param
            ) -> Self {
                Self {
                    config_: config,
                    #factory_init
                    #child_provider_init
                    #provider_init
                    child_: ::core::option::Option::None,
                    #started_init
                    #offset_init
                    buffer_: ::core::option::Option::None,
                    done_: ::core::option::Option::None,
                }
            }

            /// 创建下一个元素子机并把其 `start()` 投影成 `NeedElemOrEnd`。
            fn __denco_begin_next_(
                &mut self,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                let __child = #child_expr;
                let __action = ::abs_denco::message::TrMessageDecoder::start(&__child);
                self.child_ = ::core::option::Option::Some(__child);
                #started_reset
                #elem_or_end
            }

            /// 收尾：把缓冲装配成声明的容器类型。
            fn __denco_finish_list_(
                &mut self,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                #finish_body
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageDecoder for #name<#(#args),*>
        #where_tokens
        {
            type Output = #decl_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                ::abs_denco::message::DecodeAction::NeedSeqBegin
            }

            fn on_event(
                &mut self,
                event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                if self.done_.is_some() {
                    return ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    );
                }
                if self.buffer_.is_none() {
                    let ::abs_denco::message::TokenEvent::SeqBegin { #count_binding } = event
                    else {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    };
                    #count_check
                    self.buffer_ = ::core::option::Option::Some(#buffer_new);
                    #empty_seq_early
                    return self.__denco_begin_next_();
                }
                #seq_end_guard
                let __action = match self.child_.as_mut() {
                    ::core::option::Option::Some(__child) => {
                        ::abs_denco::message::TrMessageDecoder::on_event(__child, event)?
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                #started_set
                if !matches!(__action, ::abs_denco::message::DecodeAction::Done) {
                    return ::core::result::Result::Ok(__action);
                }
                let __output = match self.child_.take() {
                    ::core::option::Option::Some(__child) => {
                        match ::abs_denco::message::TrMessageDecoder::finish(__child) {
                            ::core::result::Result::Ok(__output) => __output,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                #place_value
                #advance
            }

            fn finish(self) -> ::core::result::Result<Self::Output, Self> {
                match self.done_ {
                    ::core::option::Option::Some(__done) => {
                        ::core::result::Result::Ok(__done)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }
    };
    definitions.push(definition);
    Ok(DecMachineTokens {
        definitions_: definitions,
        ident_: name,
        args_: args,
        generics_: generics,
        provider_ty_: provider_field.as_ref().map(|_| provider_ty),
        child_provider_ty_: child_child_provider_ty,
        factory_ty_: child_factory_ty,
        provider_index_: provider.index_,
        child_provider_index_: child_provider_index,
        predicates_: predicates,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 单值包装子机（batch 6：`Box/Rc/Arc<T>`）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成单值包装子机（`Box<T, A>` / `Rc<T>` / `Arc<T>`）。
///
/// 包装容器在 wire 上就是内部值本身（没有额外的 begin/end 动作），因此子机
/// 把内部子机的动作原样转发，内部子机 `Done` 后按包装容器自身的 allocator
/// 装箱（`Box::new_in` / `Rc::new` / `Arc::new`）。
///
/// - 内部是 leaf / 借用 leaf：递归生成叶子子机（借用 leaf 即时拷贝进 arena）；
/// - 内部是用户类型：复用父 parser 既有用户子机槽（`__C{n}`）：包装机持有
///   `Option<__C{n}>`，构造时由父机 `take()` 传入，`start()` / `on_event()`
///   原样转发。
fn emit_dec_wrapper_machine_(
    container: WrapperKind,
    node: &Node,
    inner: &Node,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &DecMachineCtx<'_>,
) -> Result<DecMachineTokens> {
    let inner_decl_ty = schema_::wrapper_inner_ty_(decl_ty);
    let wrap_allocator = node.site_.alloc_.clone();
    if matches!(inner.wire_, Wire::User) {
        return emit_dec_wrapper_user_machine_(
            container,
            node,
            &inner_decl_ty,
            decl_ty,
            ordinal,
            ctx,
        );
    }
    let provider = ProviderSpec::collect_(node, decl_ty, ctx)?;
    let provider_ty = provider.type_tokens_();
    let provider_field = provider.field_tokens_(ctx)?;
    let mut definitions: Vec<TokenStream2> = Vec::new();
    let mut generics = lifetimes_of_ty_(decl_ty);
    for decl in provider.generic_decls_(ctx)? {
        generics.push(decl);
    }
    let mut predicates: Vec<TokenStream2> = Vec::new();
    let child = emit_dec_machines_(inner, &inner_decl_ty, ordinal, ctx)?;
    definitions.extend(child.definitions_.iter().cloned());
    for decl in child.generics_.iter() {
        generics.push(decl.clone());
    }
    predicates.extend(child.predicates_.iter().cloned());
    let child_ty = child.machine_ty_tokens_();
    let child_provider_arg = if child.needs_provider_() {
        quote! { provider.clone() }
    } else {
        quote! { () }
    };
    let child_child_provider_arg = if child.needs_child_provider_() {
        quote! { child_provider.clone() }
    } else {
        quote! { () }
    };
    let child_factory_arg = if child.needs_factory_() {
        quote! { factory }
    } else {
        quote! { () }
    };
    let child_ctor = child.ctor_call_(
        &quote! { config.clone() },
        &child_provider_arg,
        &child_child_provider_arg,
        &child_factory_arg,
    );
    let child_factory_ty = child.factory_ty_.clone();
    let child_child_provider_ty = child.child_provider_ty_.clone();
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    // provider 字段只在包装容器自身 allocator 是泛型参数时才需要保存
    // （装箱表达式走 `AllocProvider::alloc(&self.__provider_i_)`）；若 provider
    // 只为内部子机构造而存在，则只在 `new_` 的形参里使用。
    let store_provider =
        provider_field.is_some() && matches!(wrap_allocator, AllocatorKind::Param { .. });
    let provider_decl = match (&provider_field, store_provider) {
        (Some((field, ty)), true) => Some(quote! { #field: #ty, }),
        _ => None,
    };
    let provider_param = match &provider_field {
        Some((_, ty)) => quote! { provider: #ty, },
        None => quote! { _provider: (), },
    };
    let provider_init = match (&provider_field, store_provider) {
        (Some((field, _)), true) => Some(quote! { #field: provider, }),
        _ => None,
    };
    let child_provider_field = child_child_provider_ty
        .as_ref()
        .map(|ty| quote! { __child_provider_: #ty, });
    let child_provider_param = match &child_child_provider_ty {
        Some(ty) => quote! { child_provider: #ty, },
        None => quote! { _child_provider: (), },
    };
    let child_provider_init = child_child_provider_ty
        .as_ref()
        .map(|_| quote! { __child_provider_: child_provider, });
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
    let wrap_expr = container.wrap_expr_(quote! { __inner }, &wrap_allocator);
    let where_tokens = if predicates.is_empty() {
        quote! {}
    } else {
        quote! { where #(#predicates),* }
    };
    let tag_width = &ctx.tag_width_;
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = dec_machine_name_(ctx, ordinal_value, "_Wrapper");
    let definition = quote! {
        /// denco 内部：单值包装解码子机（内部 leaf / 借用 leaf）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*> {
            #factory_field
            #child_provider_field
            #provider_decl
            child_: ::core::option::Option<#child_ty>,
            done_: ::core::option::Option<#decl_ty>,
        }

        impl<#(#generics),*> #name<#(#args),*>
        #where_tokens
        {
            /// 构造单值包装子机（内部子机在此一次性构造）。
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #provider_param
                #child_provider_param
                #factory_param
            ) -> Self {
                let __child = #child_ctor;
                Self {
                    #factory_init
                    #child_provider_init
                    #provider_init
                    child_: ::core::option::Option::Some(__child),
                    done_: ::core::option::Option::None,
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageDecoder for #name<#(#args),*>
        #where_tokens
        {
            type Output = #decl_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                match self.child_.as_ref() {
                    ::core::option::Option::Some(__child) => {
                        ::abs_denco::message::TrMessageDecoder::start(__child)
                    }
                    ::core::option::Option::None => ::abs_denco::message::DecodeAction::Done,
                }
            }

            fn on_event(
                &mut self,
                event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                if self.done_.is_some() {
                    return ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    );
                }
                let __action = match self.child_.as_mut() {
                    ::core::option::Option::Some(__child) => {
                        ::abs_denco::message::TrMessageDecoder::on_event(__child, event)?
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                if !matches!(__action, ::abs_denco::message::DecodeAction::Done) {
                    return ::core::result::Result::Ok(__action);
                }
                let __inner = match self.child_.take() {
                    ::core::option::Option::Some(__child) => {
                        match ::abs_denco::message::TrMessageDecoder::finish(__child) {
                            ::core::result::Result::Ok(__inner) => __inner,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                self.done_ = ::core::option::Option::Some(#wrap_expr);
                ::core::result::Result::Ok(::abs_denco::message::DecodeAction::Done)
            }

            fn finish(self) -> ::core::result::Result<Self::Output, Self> {
                match self.done_ {
                    ::core::option::Option::Some(__done) => {
                        ::core::result::Result::Ok(__done)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }
    };
    definitions.push(definition);
    Ok(DecMachineTokens {
        definitions_: definitions,
        ident_: name,
        args_: args,
        generics_: generics,
        provider_ty_: provider_field.as_ref().map(|_| provider_ty),
        child_provider_ty_: child_child_provider_ty,
        factory_ty_: child_factory_ty,
        provider_index_: provider.index_,
        child_provider_index_: None,
        predicates_: predicates,
    })
}

/// 生成“内部是用户类型”的单值包装子机（转发父 parser 的 `__C{n}` 子机）。
///
/// 用户类型的解码入口返回 `impl TrMessageDecoder`（不可命名），因此包装机不能
/// 具体构造它；改为持有父 parser 既有用户子机槽（`Option<__C{n}>`，构造时由
/// 父机 `take()` 传入），`start()` / `on_event()` 原样转发，`Done` 后装箱。
fn emit_dec_wrapper_user_machine_(
    container: WrapperKind,
    node: &Node,
    inner_decl_ty: &Type,
    decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &DecMachineCtx<'_>,
) -> Result<DecMachineTokens> {
    let wrap_allocator = node.site_.alloc_.clone();
    // provider 收集只为声明子用户类型 allocator 实参的泛型（`__P_i`）与装箱
    // 需要的 provider；包装机的装箱 allocator 与子用户类型 allocator 独立，
    // 单 provider 限制下两者必须同索引（不同索引在 `collect_` 处报错）。
    let provider = ProviderSpec::collect_(node, decl_ty, ctx)?;
    let provider_ty = provider.type_tokens_();
    let provider_field = provider.field_tokens_(ctx)?;
    let pair_ordinal = *ordinal;
    let child_ident = match ctx.user_pair_names_ {
        Some((child_ident, _factory_ident)) => child_ident.clone(),
        None => format_ident!("__MC{}", pair_ordinal),
    };
    let mut generics = lifetimes_of_ty_(decl_ty);
    for decl in provider.generic_decls_(ctx)? {
        generics.push(decl);
    }
    generics.push(quote! {
        #child_ident: ::abs_denco::message::TrMessageDecoder<Output = #inner_decl_ty>
    });
    let generics = dedupe_generics_(&generics);
    let args = generic_args_(&generics);
    let store_provider =
        provider_field.is_some() && matches!(wrap_allocator, AllocatorKind::Param { .. });
    let provider_decl = match (&provider_field, store_provider) {
        (Some((field, ty)), true) => Some(quote! { #field: #ty, }),
        _ => None,
    };
    let provider_param = match (&provider_field, store_provider) {
        (Some((_, ty)), true) => quote! { provider: #ty, },
        (Some((_, ty)), false) => quote! { _provider: #ty, },
        (None, _) => quote! { _provider: (), },
    };
    let provider_init = match (&provider_field, store_provider) {
        (Some((field, _)), true) => Some(quote! { #field: provider, }),
        _ => None,
    };
    let wrap_expr = container.wrap_expr_(quote! { __inner }, &wrap_allocator);
    let tag_width = &ctx.tag_width_;
    let name = dec_machine_name_(ctx, pair_ordinal, "_WrapperUser");
    *ordinal += 1usize;
    let definition = quote! {
        /// denco 内部：单值包装解码子机（内部是用户类型，转发父机子机槽）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*> {
            #provider_decl
            child_: ::core::option::Option<#child_ident>,
            done_: ::core::option::Option<#decl_ty>,
        }

        impl<#(#generics),*> #name<#(#args),*> {
            /// 构造转发包装子机；`child` 是父 parser 已构造好的用户子机。
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #provider_param
                _child_provider: (),
                child: ::core::option::Option<#child_ident>,
            ) -> Self {
                let _ = config;
                Self {
                    #provider_init
                    child_: child,
                    done_: ::core::option::Option::None,
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageDecoder for #name<#(#args),*> {
            type Output = #decl_ty;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                match self.child_.as_ref() {
                    ::core::option::Option::Some(__child) => {
                        ::abs_denco::message::TrMessageDecoder::start(__child)
                    }
                    ::core::option::Option::None => ::abs_denco::message::DecodeAction::Done,
                }
            }

            fn on_event(
                &mut self,
                event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                if self.done_.is_some() {
                    return ::core::result::Result::Err(
                        ::abs_denco::message::TrMessageError::UnexpectedToken,
                    );
                }
                let __action = match self.child_.as_mut() {
                    ::core::option::Option::Some(__child) => {
                        ::abs_denco::message::TrMessageDecoder::on_event(__child, event)?
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                if !matches!(__action, ::abs_denco::message::DecodeAction::Done) {
                    return ::core::result::Result::Ok(__action);
                }
                let __inner = match self.child_.take() {
                    ::core::option::Option::Some(__child) => {
                        match ::abs_denco::message::TrMessageDecoder::finish(__child) {
                            ::core::result::Result::Ok(__inner) => __inner,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                self.done_ = ::core::option::Option::Some(#wrap_expr);
                ::core::result::Result::Ok(::abs_denco::message::DecodeAction::Done)
            }

            fn finish(self) -> ::core::result::Result<Self::Output, Self> {
                match self.done_ {
                    ::core::option::Option::Some(__done) => {
                        ::core::result::Result::Ok(__done)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }
    };
    Ok(DecMachineTokens {
        definitions_: vec![definition],
        ident_: name,
        args_: args,
        generics_: generics,
        provider_ty_: provider_field.as_ref().map(|_| provider_ty),
        child_provider_ty_: None,
        factory_ty_: Some(quote! { ::core::option::Option<#child_ident> }),
        provider_index_: provider.index_,
        child_provider_index_: None,
        predicates_: Vec::new(),
    })
}

/// 子机在父机 ctor 里 `child_provider` 实参对应的 provider 索引。
///
/// `DecMachineTokens::child_provider_index_()` 只覆盖「本机 + 一个用户元素」的
/// 单层形态；嵌套容器（seq/map 的 child 本身是容器机）需要把**最内层**用户
/// 元素的 provider 索引透传给父机，因此这里读取子机已归约好的索引。
fn child_provider_index_for_machine_(child: &DecMachineTokens) -> Option<usize> {
    if child.needs_child_provider_() {
        child.child_provider_index_()
    } else {
        None
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 字段位置 Option 适配器
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 生成字段位置 `Option<容器>` 的 `or_null()` 适配器子机（S2 批次 1+ 使用）。
///
/// 适配器把内层子机的 `start()` 动作整体 `or_null()`：token 层探测到格式的
/// 显式 null 时发 `TokenEvent::Null`（无 kind），适配器直接产出 `None`；否则
/// 构造内层子机并转发事件。与元素位置 `Vec<Option<E>>` 的「槽 + allow_null」
/// 路径不可混用。
///
/// # Errors
///
/// 内层机器必须已生成（其泛型会被适配器继承）；`_decl_ty` 是声明类型
/// （`Option<内层>`，由调用方保证外层是 `Option`），适配器的输出类型由内层机器
/// 的 `Output` 关联类型给出，不直接使用声明 tokens（保留参数是为了与
/// [`emit_dec_machines_`] 的接线形状一致）。
pub(crate) fn emit_dec_option_field_machine_(
    inner: &DecMachineTokens,
    _decl_ty: &Type,
    ordinal: &mut usize,
    ctx: &DecMachineCtx<'_>,
) -> Result<DecMachineTokens> {
    let ordinal_value = *ordinal;
    *ordinal += 1usize;
    let name = dec_machine_name_(ctx, ordinal_value, "_OptField");
    let tag_width = &ctx.tag_width_;
    let inner_ty = inner.machine_ty_tokens_();
    let inner_output_ty = quote! {
        <#inner_ty as ::abs_denco::message::TrMessageDecoder>::Output
    };
    let generics = inner.generics_.clone();
    let args = inner.args_.clone();
    let provider_field_decl = inner
        .provider_ty_
        .as_ref()
        .map(|ty| quote! { __provider_field_: #ty, });
    let child_provider_field_decl = inner
        .child_provider_ty_
        .as_ref()
        .map(|ty| quote! { __child_provider_: #ty, });
    let factory_field_decl = inner
        .factory_ty_
        .as_ref()
        .map(|ty| quote! { __factory_: #ty, });
    let provider_param = match &inner.provider_ty_ {
        Some(ty) => quote! { provider: #ty, },
        None => quote! { _provider: (), },
    };
    let child_provider_param = match &inner.child_provider_ty_ {
        Some(ty) => quote! { child_provider: #ty, },
        None => quote! { _child_provider: (), },
    };
    let factory_param = match &inner.factory_ty_ {
        Some(ty) => quote! { factory: #ty, },
        None => quote! { _factory: (), },
    };
    let provider_init = inner
        .provider_ty_
        .as_ref()
        .map(|_| quote! { __provider_field_: provider, });
    let child_provider_init = inner
        .child_provider_ty_
        .as_ref()
        .map(|_| quote! { __child_provider_: child_provider, });
    let factory_init = inner
        .factory_ty_
        .as_ref()
        .map(|_| quote! { __factory_: factory, });
    let inner_ctor = inner.ctor_call_(
        &quote! { self.config_.clone() },
        &inner
            .provider_ty_
            .as_ref()
            .map(|_| quote! { self.__provider_field_.clone() })
            .unwrap_or_else(|| quote! { () }),
        &inner
            .child_provider_ty_
            .as_ref()
            .map(|_| quote! { self.__child_provider_.clone() })
            .unwrap_or_else(|| quote! { () }),
        &inner
            .factory_ty_
            .as_ref()
            .map(|_| quote! { self.__factory_ })
            .unwrap_or_else(|| quote! { () }),
    );
    let adapter_predicates: Vec<TokenStream2> = inner.predicates_.clone();
    let adapter_where = if adapter_predicates.is_empty() {
        quote! {}
    } else {
        quote! { where #(#adapter_predicates),* }
    };
    let definition = quote! {
        /// denco 内部：字段位置 `Option<容器>` 解码适配器（S2 可组合容器子机）。
        #[allow(non_camel_case_types)]
        struct #name<#(#generics),*> {
            config_: ::abs_denco::message::MessageConfig,
            #provider_field_decl
            #child_provider_field_decl
            #factory_field_decl
            inner_: ::core::option::Option<#inner_ty>,
            done_: ::core::option::Option<::core::option::Option<#inner_output_ty>>,
        }

        impl<#(#generics),*> #name<#(#args),*>
        #adapter_where
        {
            /// 构造字段位置 Option 适配器子机。
            fn new_(
                config: ::abs_denco::message::MessageConfig,
                #provider_param
                #child_provider_param
                #factory_param
            ) -> Self {
                Self {
                    config_: config,
                    #provider_init
                    #child_provider_init
                    #factory_init
                    inner_: ::core::option::Option::None,
                    done_: ::core::option::Option::None,
                }
            }
        }

        impl<#(#generics),*> ::abs_denco::message::TrMessageDecoder for #name<#(#args),*>
        #adapter_where
        {
            type Output = ::core::option::Option<#inner_output_ty>;

            const TAG_WIDTH: ::abs_denco::message::TagWidth = #tag_width;

            fn start(&self) -> ::abs_denco::message::DecodeAction {
                let __inner = #inner_ctor;
                ::abs_denco::message::DecodeAction::or_null(
                    ::abs_denco::message::TrMessageDecoder::start(&__inner),
                )
            }

            fn on_event(
                &mut self,
                event: ::abs_denco::message::TokenEvent<'_>,
            ) -> ::core::result::Result<
                ::abs_denco::message::DecodeAction,
                ::abs_denco::message::TrMessageError,
            > {
                if self.inner_.is_none() {
                    if matches!(event, ::abs_denco::message::TokenEvent::Null) {
                        self.done_ =
                            ::core::option::Option::Some(::core::option::Option::None);
                        return ::core::result::Result::Ok(
                            ::abs_denco::message::DecodeAction::Done,
                        );
                    }
                    self.inner_ = ::core::option::Option::Some(#inner_ctor);
                }
                let __action = match self.inner_.as_mut() {
                    ::core::option::Option::Some(__inner) => {
                        ::abs_denco::message::TrMessageDecoder::on_event(__inner, event)?
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                if !matches!(__action, ::abs_denco::message::DecodeAction::Done) {
                    return ::core::result::Result::Ok(__action);
                }
                let __output = match self.inner_.take() {
                    ::core::option::Option::Some(__inner) => {
                        match ::abs_denco::message::TrMessageDecoder::finish(__inner) {
                            ::core::result::Result::Ok(__output) => __output,
                            ::core::result::Result::Err(_) => {
                                return ::core::result::Result::Err(
                                    ::abs_denco::message::TrMessageError::UnexpectedToken,
                                );
                            }
                        }
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                };
                self.done_ =
                    ::core::option::Option::Some(::core::option::Option::Some(__output));
                ::core::result::Result::Ok(::abs_denco::message::DecodeAction::Done)
            }

            fn finish(self) -> ::core::result::Result<Self::Output, Self> {
                match self.done_ {
                    ::core::option::Option::Some(__done) => {
                        ::core::result::Result::Ok(__done)
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(self),
                }
            }
        }
    };
    Ok(DecMachineTokens {
        definitions_: vec![definition],
        ident_: name,
        args_: args,
        generics_: generics,
        provider_ty_: None,
        child_provider_ty_: None,
        factory_ty_: None,
        provider_index_: None,
        child_provider_index_: None,
        predicates_: inner.predicates_.clone(),
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// provider 收集
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 机器子树需要的 provider 集合（CP1 限制：最多一个索引；多个报错）。
///
/// 单 provider 限制覆盖批次 1/2 的全部形态（`Vec<leaf>` / `Vec<User>` 的容器
/// allocator 与元素 allocator 至多一个索引）；多 allocator 子树在后续批次扩展
/// 为元组 provider，届时改这里即可。
struct ProviderSpec {
    index_: Option<usize>,
}

impl ProviderSpec {
    /// 从单个 allocator 分类构造。
    fn from_allocator_(allocator: &AllocatorKind) -> Self {
        ProviderSpec {
            index_: match allocator {
                AllocatorKind::Param { index, .. } => Some(*index),
                _ => None,
            },
        }
    }

    /// 收集节点子树的 provider 索引。
    fn collect_(node: &Node, decl_ty: &Type, ctx: &DecMachineCtx<'_>) -> Result<Self> {
        let mut spec = ProviderSpec { index_: None };
        spec.collect_into_(node, decl_ty, ctx)?;
        Ok(spec)
    }

    fn merge_(&mut self, index: usize) -> Result<()> {
        match self.index_ {
            Some(current) if current != index => Err(Error::new(
                zyn::proc_macro2::Span::call_site(),
                "S2 解码子机暂不支持同一节点子树内使用多个 allocator provider（CP1 单 provider 限制；批次 1/2 不涉及）",
            )),
            _ => {
                self.index_ = Some(index);
                Ok(())
            }
        }
    }

    fn collect_into_(
        &mut self,
        node: &Node,
        decl_ty: &Type,
        ctx: &DecMachineCtx<'_>,
    ) -> Result<()> {
        let decl_ty = strip_option_ty_(decl_ty);
        if let AllocatorKind::Param { index, .. } = &node.site_.alloc_ {
            self.merge_(*index)?;
        }
        match &node.wire_ {
            Wire::Leaf(kind) => {
                if *kind == LeafKind::String {
                    let leaf_allocator = ctx.alloc_ctx_.leaf_allocator_(decl_ty);
                    if let AllocatorKind::Param { index, .. } = leaf_allocator {
                        self.merge_(index)?;
                    }
                }
                Ok(())
            }
            Wire::Bytes { .. } => {
                if matches!(node.site_.borrow_, BorrowPlan::CopyIntoArena) {
                    self.merge_borrowed_arena_(ctx)
                } else {
                    Ok(())
                }
            }
            Wire::Seq { elem, .. } | Wire::Set { elem, .. } => {
                let elem_ty = schema_::sequence_elem_decl_ty_(decl_ty);
                self.collect_into_(elem, &elem_ty, ctx)
            }
            Wire::User => {
                let indices = ctx.alloc_ctx_.child_provider_indices_(decl_ty);
                for index in indices {
                    self.merge_(index)?;
                }
                Ok(())
            }
            // 泛型委托不使用父类型的 allocator provider（由入口单独构造子机）。
            Wire::Delegate => Ok(()),
            Wire::Map { key, value, .. } => {
                let key_ty = schema_::map_key_ty_(decl_ty);
                let value_ty = schema_::map_value_ty_(decl_ty);
                self.collect_into_(key, &key_ty, ctx)?;
                self.collect_into_(value, &value_ty, ctx)
            }
            // batch 6：数组 / owned 切片 / 单值包装递归收集子树 provider。
            Wire::Array { elem, .. } => {
                let elem_ty = schema_::array_elem_decl_ty_(decl_ty);
                self.collect_into_(elem, &elem_ty, ctx)
            }
            Wire::OwnedSlice { elem, .. } => {
                let elem_ty = schema_::owned_slice_parts_(decl_ty)
                    .map(|(elem_ty, _)| elem_ty)
                    .unwrap_or_else(|| decl_ty.clone());
                self.collect_into_(elem, &elem_ty, ctx)
            }
            Wire::Wrapper { inner, .. } => {
                let inner_ty = schema_::wrapper_inner_ty_(decl_ty);
                self.collect_into_(inner, &inner_ty, ctx)
            }
            // 借用切片 `&'l [T]`：累积缓冲用 arena allocator（与借用 leaf 同源），
            // 元素自身若含 provider 也一并收集。
            Wire::Slice { elem, .. } => {
                let elem_ty = schema_::borrowed_slice_elem_ty_(decl_ty);
                self.collect_into_(elem, &elem_ty, ctx)?;
                self.merge_borrowed_arena_(ctx)
            }
            // 借用 leaf（`&'l str` / `&'l [u8]`）即时拷贝进 arena：arena
            // allocator 来自 `AllocContext::borrowed_allocator_kind_()`（恰好 1 个
            // allocator 参数的约定）。
            Wire::Str => self.merge_borrowed_arena_(ctx),
        }
    }

    /// 合并借用 leaf 的 arena allocator provider 索引。
    fn merge_borrowed_arena_(&mut self, ctx: &DecMachineCtx<'_>) -> Result<()> {
        match ctx.alloc_ctx_.borrowed_allocator_kind_() {
            Some(AllocatorKind::Param { index, .. }) => self.merge_(index),
            _ => Ok(()),
        }
    }

    /// provider 类型 tokens（无 provider 时 `()`）。
    fn type_tokens_(&self) -> TokenStream2 {
        match self.index_ {
            Some(index) => {
                let provider = schema_::provider_generic_ident_(index);
                quote! { #provider }
            }
            None => quote! { () },
        }
    }

    /// 机器泛型声明（allocator 参数 + provider），无 provider 时为空。
    fn generic_decls_(&self, ctx: &DecMachineCtx<'_>) -> Result<Vec<TokenStream2>> {
        let Some(index) = self.index_ else {
            return Ok(Vec::new());
        };
        let allocator = allocator_param_ident_(index, ctx)?;
        let provider = schema_::provider_generic_ident_(index);
        Ok(vec![
            quote! { #allocator: ::core::alloc::Allocator },
            quote! {
                #provider: ::abs_denco::message::__alloc::AllocProvider<#allocator>
                    + ::core::clone::Clone
            },
        ])
    }

    /// provider 字段名与类型；无 provider 时 `None`。
    fn field_tokens_(&self, ctx: &DecMachineCtx<'_>) -> Result<Option<(Ident, TokenStream2)>> {
        let Some(index) = self.index_ else {
            return Ok(None);
        };
        let _ = allocator_param_ident_(index, ctx)?;
        let provider = schema_::provider_generic_ident_(index);
        Ok(Some((
            schema_::provider_field_ident_(index),
            quote! { #provider },
        )))
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 工具
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 机器命名：`__DencoDec_<Type>_<ordinal><suffix>`。
fn dec_machine_name_(ctx: &DecMachineCtx<'_>, ordinal: usize, suffix: &str) -> Ident {
    let owner = ctx.owner_ident_;
    format_ident!("__DencoDec_{}_{}{}", owner, ordinal, suffix)
}

/// 类型 tokens：`Ident` 或 `Ident<args>`。
fn ty_tokens_(ident: &Ident, args: &[TokenStream2]) -> TokenStream2 {
    if args.is_empty() {
        quote! { #ident }
    } else {
        quote! { #ident<#(#args),*> }
    }
}

/// 用户类型元素的 child provider 类型（`()` / `__P_i`）。
fn user_child_provider_ty_(user_ty: &Type, ctx: &DecMachineCtx<'_>) -> Result<TokenStream2> {
    let indices = ctx.alloc_ctx_.child_provider_indices_(user_ty);
    if indices.len() > 1usize {
        return Err(Error::new_spanned(
            user_ty,
            "S2 解码子机暂不支持多 allocator 实参的子用户类型（CP1 单 provider 限制）",
        ));
    }
    Ok(match indices.first() {
        Some(index) => {
            let provider = schema_::provider_generic_ident_(*index);
            quote! { #provider }
        }
        None => quote! { () },
    })
}

/// 把 child provider 类型 tokens 转成「是否需要 child provider」的 Option。
fn user_child_provider_option_(tokens: &TokenStream2) -> Option<TokenStream2> {
    if tokens.to_string().trim() == "()" {
        None
    } else {
        Some(tokens.clone())
    }
}

/// allocator 参数 ident（按用户类型声明顺序）。
fn allocator_param_ident_(index: usize, ctx: &DecMachineCtx<'_>) -> Result<Ident> {
    ctx.alloc_ctx_
        .allocator_param_ident_(index)
        .cloned()
        .ok_or_else(|| {
            Error::new(
                zyn::proc_macro2::Span::call_site(),
                "allocator 参数索引超出类型声明范围",
            )
        })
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
                let ident = generic_ident_of_(generic);
                quote! { #ident }
            }
        })
        .collect()
}

/// 扫描类型 tokens 里出现的具名生命周期（`'a` 等；跳过 `'static` / `'_`）。
///
/// 借用字段用户类型（`Inner<'a, A>`）作为元素时，机器定义需要把 `'a` 声明成
/// 自己的泛型参数，否则 `C: TrMessageDecoder<Output = Inner<'a, A>>` 里的 `'a`
/// 越界。类型 tokens 来自 `syn::Type`，生命周期只会以 `'ident` 形式出现，
/// 因此这里做一次只读扫描（不改变类型语义）。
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
        if !name.is_empty() && name != "static" && name != "_" {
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

/// 用户元素类型的 child provider 索引（`Inner<A>` → `Some(0)`；`Inner` → `None`）。
fn child_provider_index_(user_ty: &Type, ctx: &DecMachineCtx<'_>) -> Result<Option<usize>> {
    let indices = ctx.alloc_ctx_.child_provider_indices_(user_ty);
    if indices.len() > 1usize {
        return Err(Error::new_spanned(
            user_ty,
            "S2 解码子机暂不支持多 allocator 实参的子用户类型（CP1 单 provider 限制）",
        ));
    }
    Ok(indices.first().copied())
}

/// 从泛型声明 tokens 提取 ident（`__P_0: ...` → `__P_0`）。
fn generic_ident_of_(generic: &TokenStream2) -> Ident {
    let text = generic.to_string();
    let ident = text
        .split(':')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    Ident::new(&ident, zyn::proc_macro2::Span::call_site())
}

/// 泛型声明去重（按 ident / 生命周期；provider 声明可能同时来自本机与递归子机）。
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

/// 容器类型 tokens（按声明 allocator 保留逐层 allocator 实参）。
fn container_ty_tokens_(
    container: SeqContainerKind,
    slot_ty: &TokenStream2,
    allocator: &AllocatorKind,
    hasher: Option<&Type>,
) -> TokenStream2 {
    if container == SeqContainerKind::HashSet {
        let path = container.path_tokens_();
        return match (hasher, allocator) {
            (None, AllocatorKind::None) => quote! { #path<#slot_ty> },
            (Some(hasher), AllocatorKind::None) => quote! { #path<#slot_ty, #hasher> },
            (Some(hasher), kind) => {
                let alloc_ty = kind.type_tokens_();
                quote! { #path<#slot_ty, #hasher, #alloc_ty> }
            }
            (None, kind) => {
                let alloc_ty = kind.type_tokens_();
                quote! {
                    #path<#slot_ty, ::std::hash::RandomState, #alloc_ty>
                }
            }
        };
    }
    let path = container.path_tokens_();
    if allocator.is_none_() {
        quote! { #path<#slot_ty> }
    } else {
        let alloc_ty = allocator.type_tokens_();
        quote! { #path<#slot_ty, #alloc_ty> }
    }
}

/// 元素是 leaf 时返回其 [`LeafKind`]（元素位置显式 null 的事件形态判断用）。
///
/// 返回 `Some` 表示元素位置 null 由 token 层发 `Value { kind, value: Null }`；
/// 返回 `None` 表示元素是容器（用户类型 / 嵌套容器），null 由 token 层发
/// [`TokenEvent::Null`](::abs_denco::message::TokenEvent::Null)。
fn elem_leaf_null_kind_(elem: &Node) -> Option<LeafKind> {
    match &elem.wire_ {
        Wire::Leaf(kind) => Some(*kind),
        Wire::Bytes { .. } => Some(LeafKind::Bytes),
        _ => None,
    }
}

/// 把子机 `start()` 动作投影成 `NeedElemOrEnd` 的表达式（PLAN D3）。
///
/// `NeedValue{kind}` 手工映射成 `ElemKind::Value(kind)`（`elem_kind()` 对叶子
/// 返回 `None` 是有意设计）；其它非容器开始动作原样返回。
fn proj_elem_or_end_expr_(allow_null: bool) -> TokenStream2 {
    quote! {
        let __elem = match __action {
            __action @ (::abs_denco::message::DecodeAction::NeedStructBegin { .. }
            | ::abs_denco::message::DecodeAction::NeedSeqBegin
            | ::abs_denco::message::DecodeAction::NeedMapBegin
            | ::abs_denco::message::DecodeAction::NeedEnumHead) => {
                match __action.elem_kind() {
                    ::core::option::Option::Some(__kind) => __kind,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            ::abs_denco::message::TrMessageError::UnexpectedToken,
                        );
                    }
                }
            }
            ::abs_denco::message::DecodeAction::NeedValue { kind } => {
                ::abs_denco::message::ElemKind::Value(kind)
            }
            ::abs_denco::message::DecodeAction::NeedValueOneOf { kinds } => {
                ::abs_denco::message::ElemKind::ValueOneOf(kinds)
            }
            __other => {
                return ::core::result::Result::Ok(__other);
            }
        };
        ::core::result::Result::Ok(::abs_denco::message::DecodeAction::NeedElemOrEnd {
            elem: __elem,
            allow_null: #allow_null,
        })
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 单测：生成物语法 / 命名 / 泛型收集（S2 CP1 基础设施自检）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[cfg(test)]
mod tests_ {
    use zyn::{
        proc_macro2::TokenStream as TokenStream2,
        quote::format_ident,
        syn::{DeriveInput, Expr, File, Type, parse_str, parse2},
    };

    use super::{
        DecMachineCtorArgs, DecMachineCtx, emit_dec_machines_, emit_dec_option_field_machine_,
    };
    use crate::{
        schema_::{
            AllocContext, AllocatorKind, LeafKind, MapContainerKind, SeqContainerKind,
            parse_schema_,
        },
        wire_::{BorrowPlan, ElemPosition, ElemSite, Node, Wire},
    };

    /// 构造测试 schema（`Probe<A: Allocator>`）。
    /// Build the test schema (`Probe<A: Allocator>`).
    ///
    /// - 目标 / Goal：为 `AllocContext` 提供一个恰有 1 个 allocator 参数的类型。
    ///   / Provide `AllocContext` with a type that has exactly one allocator param.
    /// - 手段 / Method：解析一个最小 struct 的 `DeriveInput` 并走 `parse_schema_`。
    ///   / Parse a minimal struct `DeriveInput` through `parse_schema_`.
    /// - 判定 / Criteria：解析成功且 ident 为 `Probe`。
    ///   / Parsing succeeds and the ident is `Probe`.
    fn probe_schema_() -> crate::schema_::TypeSchema {
        let input: DeriveInput =
            parse_str("struct Probe<A: ::core::alloc::Allocator> { value: u64 }")
                .expect("测试 DeriveInput 应可解析");
        parse_schema_(&input).expect("测试 schema 应可解析")
    }

    /// 构造位置语义。
    /// Build an element-site semantic record.
    fn site_(alloc: AllocatorKind, position: ElemPosition, optional: bool) -> ElemSite {
        ElemSite {
            position_: position,
            optional_: optional,
            alloc_: alloc,
            borrow_: BorrowPlan::Owned,
        }
    }

    /// 构造叶子节点。
    /// Build a leaf node.
    fn leaf_node_(kind: LeafKind, position: ElemPosition, optional: bool) -> Node {
        Node {
            site_: site_(AllocatorKind::None, position, optional),
            wire_: Wire::Leaf(kind),
        }
    }

    /// 构造序列节点。
    /// Build a sequence node.
    fn seq_node_(container: SeqContainerKind, elem: Node) -> Node {
        Node {
            site_: site_(AllocatorKind::None, ElemPosition::Field, false),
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
            site_: site_(AllocatorKind::None, ElemPosition::Field, false),
            wire_: Wire::Map {
                container,
                key: Box::new(leaf_node_(LeafKind::String, ElemPosition::MapKey, false)),
                value: Box::new(Node {
                    site_: site_(AllocatorKind::None, ElemPosition::MapValue, false),
                    wire_: Wire::User,
                }),
                hasher: None,
            },
        }
    }

    /// 断言一批生成物是合法 Rust（`syn::File`）。
    /// Assert the generated items are valid Rust (`syn::File`).
    ///
    /// - 目标 / Goal：机器定义 tokens 语法正确。
    ///   / The machine definition tokens are syntactically valid.
    /// - 手段 / Method：拼接全部定义并 `syn::parse2::<File>`。
    ///   / Concatenate all definitions and parse them as `syn::File`.
    /// - 判定 / Criteria：解析成功（否则 panic 并打印失败 tokens）。
    ///   / Parsing succeeds (otherwise panic with the failing tokens).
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

    /// 验证叶子子机生成：命名、输出类型与构造表达式。
    /// Verify leaf machine generation: naming, output type, constructor.
    ///
    /// - 目标 / Goal：`Vec<u64>` 的元素叶子生成 `__DencoDec_Probe_0` 且语法合法。
    ///   / A `u64` leaf element yields `__DencoDec_Probe_0` and valid syntax.
    /// - 手段 / Method：用最小 schema + `u64` 叶子节点调 `emit_dec_machines_`。
    ///   / Call `emit_dec_machines_` with the minimal schema and a `u64` leaf node.
    /// - 判定 / Criteria：定义可解析、类型 tokens 含机器名、ctor 可解析、无泛型。
    ///   / Definitions parse, ty tokens contain the name, ctor parses, no generics.
    #[test]
    fn dec_leaf_machine_parses_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let tag_width = schema.tag_width.tokens();
        let ctx = DecMachineCtx {
            owner_ident_: &owner,
            tag_width_: tag_width,
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: None,
        };
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("u64").expect("类型应可解析");
        let node = leaf_node_(LeafKind::U64, ElemPosition::Field, false);
        let tokens =
            emit_dec_machines_(&node, &decl_ty, &mut ordinal, &ctx).expect("叶子子机应可生成");
        assert_definitions_parse_(tokens.definitions_());
        assert!(
            tokens
                .machine_ty_tokens_()
                .to_string()
                .contains("__DencoDec_Probe_0"),
            "机器类型 tokens 应含生成名：{}",
            tokens.machine_ty_tokens_()
        );
        assert!(
            tokens.machine_generics_().is_empty(),
            "无 allocator 的叶子机不应有泛型"
        );
        let ctor = tokens.machine_ctor_expr_(&DecMachineCtorArgs {
            config_: zyn::quote::quote! { config },
            provider_: zyn::quote::quote! { () },
            child_provider_: zyn::quote::quote! { () },
            factory_: zyn::quote::quote! { () },
        });
        assert_ctor_parses_(&ctor);
    }

    /// 验证 `Vec<u64>` 序列子机生成。
    /// Verify `Vec<u64>` sequence machine generation.
    ///
    /// - 目标 / Goal：`Vec<u64>` 生成递归组合的序列子机且语法合法。
    ///   / `Vec<u64>` yields a recursively composed sequence machine with valid syntax.
    /// - 手段 / Method：构造 Seq{container: Vec, elem: Leaf(U64)} 并生成。
    ///   / Build Seq{container: Vec, elem: Leaf(U64)} and emit.
    /// - 判定 / Criteria：两次定义（叶子机 + 序列机）可解析、顶层类型是序列机、
    ///   无泛型、ctor 可解析。
    ///   / Two definitions (leaf + seq) parse, top ty is the seq machine, no
    ///   generics, ctor parses.
    #[test]
    fn dec_seq_leaf_machine_parses_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let tag_width = schema.tag_width.tokens();
        let ctx = DecMachineCtx {
            owner_ident_: &owner,
            tag_width_: tag_width,
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: None,
        };
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Vec<u64>").expect("类型应可解析");
        let node = seq_node_(
            SeqContainerKind::Vec,
            leaf_node_(LeafKind::U64, ElemPosition::SeqElem, false),
        );
        let tokens =
            emit_dec_machines_(&node, &decl_ty, &mut ordinal, &ctx).expect("序列子机应可生成");
        assert_definitions_parse_(tokens.definitions_());
        assert_eq!(tokens.definitions_().len(), 2usize, "应生成叶子机 + 序列机");
        assert!(
            tokens
                .machine_ty_tokens_()
                .to_string()
                .contains("__DencoDec_Probe_1"),
            "顶层应是序号 1 的序列机：{}",
            tokens.machine_ty_tokens_()
        );
        assert!(
            tokens.machine_generics_().is_empty(),
            "无 allocator 时无泛型"
        );
        let ctor = tokens.machine_ctor_expr_(&DecMachineCtorArgs {
            config_: zyn::quote::quote! { config },
            provider_: zyn::quote::quote! { () },
            child_provider_: zyn::quote::quote! { () },
            factory_: zyn::quote::quote! { () },
        });
        assert_ctor_parses_(&ctor);
    }

    /// 验证 `Vec<Option<u64>>`（元素位置 Option）子机生成。
    /// Verify `Vec<Option<u64>>` (element-position Option) machine generation.
    ///
    /// - 目标 / Goal：元素位置 Option 由槽 `Option<C::Output>` + `allow_null`
    ///   表达，生成物语法合法。
    ///   / Element-position Option is expressed by the `Option<C::Output>` slot
    ///   plus `allow_null`, and the output is syntactically valid.
    /// - 手段 / Method：元素节点 site.optional = true 并生成序列机。
    ///   / Set element site.optional = true and emit the sequence machine.
    /// - 判定 / Criteria：定义可解析且包含 `NeedElemOrEnd` 的 `allow_null` 逻辑。
    ///   / Definitions parse and contain the `allow_null` logic of `NeedElemOrEnd`.
    #[test]
    fn dec_seq_optional_leaf_machine_parses_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let tag_width = schema.tag_width.tokens();
        let ctx = DecMachineCtx {
            owner_ident_: &owner,
            tag_width_: tag_width,
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: None,
        };
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Vec<Option<u64>>").expect("类型应可解析");
        let node = seq_node_(
            SeqContainerKind::Vec,
            leaf_node_(LeafKind::U64, ElemPosition::SeqElem, true),
        );
        let tokens =
            emit_dec_machines_(&node, &decl_ty, &mut ordinal, &ctx).expect("Option 序列应可生成");
        assert_definitions_parse_(tokens.definitions_());
        let text: TokenStream2 = tokens.definitions_().iter().cloned().collect();
        let text = text.to_string();
        assert!(
            text.contains("allow_null : true"),
            "元素位置 Option 的 allow_null 应为 true"
        );
        assert!(
            text.contains("ValueRef :: Null"),
            "leaf 元素位置 Option 应处理 `Value {{ value: ValueRef::Null }}`"
        );
    }

    /// 验证 `Vec<Option<Inner>>`（容器型元素 Option）走 `TokenEvent::Null`。
    /// Verify `Vec<Option<Inner>>` (container-type element Option) uses
    /// `TokenEvent::Null`.
    ///
    /// - 目标 / Goal：元素是用户类型时 null 事件是 `TokenEvent::Null`（无 kind）。
    ///   / When the element is a user type, the null event is `TokenEvent::Null`
    ///   (no kind).
    /// - 手段 / Method：元素节点 `Wire::User` + site.optional = true 生成序列机。
    ///   / Emit the sequence machine for a `Wire::User` element with
    ///   site.optional = true.
    /// - 判定 / Criteria：定义可解析且处理 `TokenEvent::Null`。
    ///   / Definitions parse and handle `TokenEvent::Null`.
    #[test]
    fn dec_seq_optional_user_machine_parses_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let tag_width = schema.tag_width.tokens();
        let ctx = DecMachineCtx {
            owner_ident_: &owner,
            tag_width_: tag_width,
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: None,
        };
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Vec<Option<Inner>>").expect("类型应可解析");
        let node = seq_node_(
            SeqContainerKind::Vec,
            Node {
                site_: site_(AllocatorKind::None, ElemPosition::SeqElem, true),
                wire_: Wire::User,
            },
        );
        let tokens = emit_dec_machines_(&node, &decl_ty, &mut ordinal, &ctx)
            .expect("容器型 Option 元素序列应可生成");
        assert_definitions_parse_(tokens.definitions_());
        let text: TokenStream2 = tokens.definitions_().iter().cloned().collect();
        assert!(
            text.to_string().contains("TokenEvent :: Null"),
            "容器型元素 Option 应处理 TokenEvent::Null"
        );
    }

    /// 验证 `Vec<String<A>>` 的 provider 泛型收集。
    /// Verify provider generics collection for `Vec<String<A>>`.
    ///
    /// - 目标 / Goal：`String<A>` 元素的 allocator 进入机器泛型（`A` + `__P_0`）。
    ///   / The `String<A>` element allocator lands in the machine generics
    ///   (`A` + `__P_0`).
    /// - 手段 / Method：schema 声明 `A: Allocator`，元素节点 Leaf(String) 且
    ///   site.alloc = Param(A)，生成 `Vec<String<A>>` 序列机。
    ///   / With `A: Allocator` declared, emit the `Vec<String<A>>` sequence
    ///   machine for a Leaf(String) element whose site alloc is `Param(A)`.
    /// - 判定 / Criteria：定义可解析、泛型含 `A` 与 `__P_0`、provider 形参存在。
    ///   / Definitions parse, generics include `A` and `__P_0`, provider param exists.
    #[test]
    fn dec_seq_string_provider_generics_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let tag_width = schema.tag_width.tokens();
        let ctx = DecMachineCtx {
            owner_ident_: &owner,
            tag_width_: tag_width,
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: None,
        };
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Vec<abs_str::String<A>>").expect("类型应可解析");
        let ident_a = zyn::proc_macro2::Ident::new("A", zyn::proc_macro2::Span::call_site());
        let elem = Node {
            site_: site_(
                AllocatorKind::Param {
                    ident: ident_a,
                    index: 0usize,
                },
                ElemPosition::SeqElem,
                false,
            ),
            wire_: Wire::Leaf(LeafKind::String),
        };
        let node = seq_node_(SeqContainerKind::Vec, elem);
        let tokens =
            emit_dec_machines_(&node, &decl_ty, &mut ordinal, &ctx).expect("String 序列应可生成");
        assert_definitions_parse_(tokens.definitions_());
        let generics: String = tokens
            .machine_generics_()
            .iter()
            .map(|generic| generic.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            generics.contains("A :"),
            "泛型应含 allocator 参数 A：{generics}"
        );
        assert!(
            generics.contains("__P_0"),
            "泛型应含 provider __P_0：{generics}"
        );
        assert!(
            !tokens.provider_ty_().to_string().trim().is_empty(),
            "序列机应声明 provider 形参"
        );
    }

    /// 验证 `Vec<Inner>`（用户类型元素）复用父 parser 泛型。
    /// Verify `Vec<Inner>` (user element) reuses the parent parser generics.
    ///
    /// - 目标 / Goal：用户类型元素不生成新机器，改为 `__MC{k}` / `__MF{k}` 泛型。
    ///   / A user element generates no new machine; it becomes `__MC{k}` /
    ///   `__MF{k}` generics.
    /// - 手段 / Method：元素节点 `Wire::User`，声明类型 `Vec<Inner>` 生成序列机。
    ///   / Emit the sequence machine for a `Wire::User` element typed `Vec<Inner>`.
    /// - 判定 / Criteria：只生成 1 个定义（序列机）、泛型含 `__MC0` 与 `__MF0`。
    ///   / Only one definition (the seq machine) is generated, and generics include
    ///   `__MC0` and `__MF0`.
    #[test]
    fn dec_seq_user_machine_generics_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let tag_width = schema.tag_width.tokens();
        let ctx = DecMachineCtx {
            owner_ident_: &owner,
            tag_width_: tag_width,
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: None,
        };
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Vec<Inner>").expect("类型应可解析");
        let node = seq_node_(
            SeqContainerKind::Vec,
            Node {
                site_: site_(AllocatorKind::None, ElemPosition::SeqElem, false),
                wire_: Wire::User,
            },
        );
        let tokens =
            emit_dec_machines_(&node, &decl_ty, &mut ordinal, &ctx).expect("用户类型序列应可生成");
        assert_definitions_parse_(tokens.definitions_());
        assert_eq!(
            tokens.definitions_().len(),
            1usize,
            "用户类型元素不应生成额外机器"
        );
        let generics: String = tokens
            .machine_generics_()
            .iter()
            .map(|generic| generic.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(generics.contains("__MC0"), "泛型应含 __MC0：{generics}");
        assert!(generics.contains("__MF0"), "泛型应含 __MF0：{generics}");
        assert_eq!(
            tokens.factory_ty_().to_string().trim(),
            "__MF0",
            "用户元素机器的工厂类型应是 __MF0"
        );
    }

    /// 验证 `Vec<Vec<u64>>` 递归组合生成两台序列机。
    /// Verify `Vec<Vec<u64>>` recursively yields two sequence machines.
    ///
    /// - 目标 / Goal：嵌套序列由递归机器组合，语法合法且机器数等于树节点数。
    ///   / Nested sequences compose recursively with valid syntax and one machine
    ///   per tree node.
    /// - 手段 / Method：构造 Seq{Seq{Leaf}} 并生成。
    ///   / Build Seq{Seq{Leaf}} and emit.
    /// - 判定 / Criteria：3 个定义（叶 + 内层序列 + 外层序列）可解析。
    ///   / Three definitions (leaf + inner seq + outer seq) parse.
    #[test]
    fn dec_nested_seq_machines_parse_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let tag_width = schema.tag_width.tokens();
        let ctx = DecMachineCtx {
            owner_ident_: &owner,
            tag_width_: tag_width,
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: None,
        };
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Vec<Vec<u64>>").expect("类型应可解析");
        let inner = seq_node_(
            SeqContainerKind::Vec,
            leaf_node_(LeafKind::U64, ElemPosition::SeqElem, false),
        );
        let node = seq_node_(SeqContainerKind::Vec, inner);
        let tokens =
            emit_dec_machines_(&node, &decl_ty, &mut ordinal, &ctx).expect("嵌套序列应可生成");
        assert_definitions_parse_(tokens.definitions_());
        assert_eq!(
            tokens.definitions_().len(),
            3usize,
            "嵌套两层序列 + 叶子应有 3 个机器定义"
        );
        assert_eq!(ordinal, 3usize, "序号游标应按先序遍历推进 3 次");
    }

    /// 验证字段位置 `Option<Vec<u64>>` 适配器子机生成。
    /// Verify the field-position `Option<Vec<u64>>` adapter machine.
    ///
    /// - 目标 / Goal：字段位置 Option 生成 `or_null()` 适配器且语法合法。
    ///   / A field-position Option yields an `or_null()` adapter with valid syntax.
    /// - 手段 / Method：先生成 `Vec<u64>` 序列机，再用
    ///   `emit_dec_option_field_machine_` 包一层。
    ///   / Emit the `Vec<u64>` seq machine, then wrap it with
    ///   `emit_dec_option_field_machine_`.
    /// - 判定 / Criteria：定义可解析、类型名含 `_OptField`、输出是 `Option<...>`。
    ///   / Definitions parse, the type name contains `_OptField`, and the output is
    ///   `Option<...>`.
    #[test]
    fn dec_option_field_machine_parses_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let tag_width = schema.tag_width.tokens();
        let ctx = DecMachineCtx {
            owner_ident_: &owner,
            tag_width_: tag_width,
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: None,
        };
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("Option<Vec<u64>>").expect("类型应可解析");
        let node = seq_node_(
            SeqContainerKind::Vec,
            leaf_node_(LeafKind::U64, ElemPosition::SeqElem, false),
        );
        let inner =
            emit_dec_machines_(&node, &decl_ty, &mut ordinal, &ctx).expect("内层序列应可生成");
        let option_tokens = emit_dec_option_field_machine_(&inner, &decl_ty, &mut ordinal, &ctx)
            .expect("字段位置 Option 适配器应可生成");
        assert_definitions_parse_(option_tokens.definitions_());
        assert!(
            option_tokens
                .machine_ty_tokens_()
                .to_string()
                .contains("_OptField"),
            "适配器类型名应含 _OptField：{}",
            option_tokens.machine_ty_tokens_()
        );
        let text: TokenStream2 = option_tokens.definitions_().iter().cloned().collect();
        assert!(
            text.to_string().contains(":: core :: option :: Option <"),
            "适配器输出应是 Option<...>"
        );
    }

    /// 验证 map value 是裸用户类型时生成用户 value 子机。
    /// Verify the map machine with a bare user-typed value.
    ///
    /// - 目标 / Goal：`BTreeMap<String, Inner>` 的 value 分支复用 `__MC0` / `__MF0`
    ///   泛型（批次 5），生成物语法合法。
    ///   / The `BTreeMap<String, Inner>` value branch reuses the `__MC0` / `__MF0`
    ///   generics (batch 5) and the generated items are syntactically valid.
    /// - 手段 / Method：构造 map + `Wire::User` value 节点，带
    ///   `user_pair_names_` 调 `emit_dec_machines_`。
    ///   / Build a map node with a `Wire::User` value and call
    ///   `emit_dec_machines_` with `user_pair_names_`.
    /// - 判定 / Criteria：定义可解析、含 `__MC0` / `__MF0` 泛型、只生成 1 份机器
    ///   定义（用户子机复用父 parser，不新造定义）。
    ///   / Definitions parse, mention the `__MC0` / `__MF0` generics, and only one
    ///   machine definition is emitted (the user submachine is reused).
    #[test]
    fn dec_map_user_machine_parses_() {
        let schema = probe_schema_();
        let alloc_ctx = AllocContext::new_(&schema);
        let owner = schema.ident.clone();
        let tag_width = schema.tag_width.tokens();
        let child = format_ident!("__MC0");
        let factory = format_ident!("__MF0");
        let ctx = DecMachineCtx {
            owner_ident_: &owner,
            tag_width_: tag_width,
            alloc_ctx_: &alloc_ctx,
            user_pair_names_: Some((&child, &factory)),
        };
        let mut ordinal = 0usize;
        let decl_ty: Type = parse_str("BTreeMap<String, Inner>").expect("类型应可解析");
        let node = map_user_node_(MapContainerKind::BTreeMap);
        let tokens = emit_dec_machines_(&node, &decl_ty, &mut ordinal, &ctx)
            .expect("map 用户 value 应可生成");
        assert_definitions_parse_(tokens.definitions_());
        assert_eq!(
            tokens.definitions_().len(),
            1usize,
            "用户 value 不新造子机定义"
        );
        let text: TokenStream2 = tokens.definitions_().iter().cloned().collect();
        let text = text.to_string();
        assert!(text.contains("__MC0"), "机器应复用 __MC0 泛型：{text}");
        assert!(text.contains("__MF0"), "机器应复用 __MF0 泛型：{text}");
        assert!(
            tokens.machine_ty_tokens_().to_string().contains("_Map"),
            "机器类型名应含 _Map：{}",
            tokens.machine_ty_tokens_()
        );
    }
}
