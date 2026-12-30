//! `TrHasTypeId` 的代码生成。
//!
//! 生成逻辑只依赖 [`TypeSchema`]（具名 struct / tuple struct / enum），把字段与
//! 变体按 issue #8 §4 的 v2 规范语法展开成隐藏 `Hasher32` / `Hasher64` /
//! `Hasher128` 的调用序列。哈希算法完全由 `abs_denco` 的 feature 决定。
//!
//! 本生成器**不**读取或哈希 `#[denco(tag)]` / `#[denco(tag_width)]`：它们只在
//! `MpStructLayout::MapTag` / `MpEnumIdentity::Tagged` 等 format 级布局下生效，
//! 属于运行时 `MpFormatConfig` 的选择，不是类型 schema 的一部分。
//!
//! `#[denco(skip)]` 字段与 `PhantomData<T>` 字段不参与；
//! `#[denco(default)]` / `#[denco(alias)]` 不参与；`#[denco(rename)]` 参与。

use zyn::{
    proc_macro2::TokenStream as TokenStream2,
    quote::quote,
    syn::{Ident, Type},
};

use crate::schema_::{
    self, FieldSchema, Presence, StructSchema, TypeSchema, TypeShape, VariantShape,
};

/// 生成 `impl abs_denco::type_id::TrHasTypeId`。
pub(crate) fn expand_(schema: &TypeSchema) -> TokenStream2 {
    let ident = &schema.ident;
    let params = schema.encode_impl_params_();
    let args = schema.generic_args_();
    let target = if args.is_empty() {
        quote! { #ident }
    } else {
        quote! { #ident<#(#args),*> }
    };
    let bounds = collect_bounds_(schema);
    // 用户 `where` 谓词（`Self` 就是用户类型，原样转发）在前，框架追加的
    // `TrHasTypeId` 字段约束在后。
    let mut predicates = schema.user_where_predicates_();
    predicates.extend(
        bounds
            .iter()
            .map(|ty| quote! { #ty: ::abs_denco::type_id::TrHasTypeId }),
    );
    let where_clause = schema_::where_tokens_(&predicates);
    let segments = segments_(schema);
    let body_128 = hash_body_(&segments, Width::U128);
    let body_64 = hash_body_(&segments, Width::U64);
    let body_32 = hash_body_(&segments, Width::U32);
    let type_name = quote! {
        ::core::concat!(::core::module_path!(), "::", ::core::stringify!(#ident))
    };
    quote! {
        impl<#(#params),*> ::abs_denco::type_id::TrHasTypeId for #target #where_clause {
            const TYPE_ID_128: u128 = { #body_128 };
            const TYPE_ID_64: u64 = { #body_64 };
            const TYPE_ID_32: u32 = { #body_32 };
            const TYPE_NAME: &'static str = #type_name;
        }
    }
}

/// 收集需要 `TrHasTypeId` 约束的参与字段类型。
///
/// v0.2 只允许 lifetime 与 allocator 类型参数，因此这里不需要像 v0.1 那样
/// 展开泛型实参；直接约束字段声明类型即可。
fn collect_bounds_(schema: &TypeSchema) -> Vec<Type> {
    let mut out = Vec::new();
    match &schema.shape {
        TypeShape::Struct(struct_schema) => collect_struct_bounds_(&struct_schema.fields, &mut out),
        TypeShape::Enum(enum_schema) => {
            for variant in &enum_schema.variants {
                match &variant.shape {
                    VariantShape::Unit => {}
                    VariantShape::Newtype(element) => out.push(element.ty.clone()),
                    VariantShape::Tuple(elements) => {
                        for element in elements {
                            out.push(element.ty.clone());
                        }
                    }
                    VariantShape::Struct(struct_schema) => {
                        collect_struct_bounds_(&struct_schema.fields, &mut out);
                    }
                }
            }
        }
    }
    out
}

/// 收集一个 struct 字段表里参与线上的字段类型。
fn collect_struct_bounds_(fields: &[FieldSchema], out: &mut Vec<Type>) {
    for field in fields {
        if participates_(field) {
            out.push(field.ty.clone());
        }
    }
}

/// 字段是否出现在规范线上 schema 中。
fn participates_(field: &FieldSchema) -> bool {
    field.presence != Presence::Skipped
}

/// 规范输入的一个片段。
enum Segment {
    /// schema 标签 / 变体形状，引用 `abs_denco` 的隐藏常量。
    Tag(&'static str),
    /// 字段数 / 变体数。
    U32(u32),
    /// `::core::module_path!()`。
    ModulePath,
    /// 长度前缀字符串。
    Str(String),
    /// 字段类型的同宽度 ID。
    Id(Type),
}

/// 三个目标宽度。
#[derive(Clone, Copy)]
enum Width {
    U32,
    U64,
    U128,
}

impl Width {
    /// 该宽度使用的隐藏 hasher 类型名。
    fn hasher_(self) -> Ident {
        let name = match self {
            Width::U32 => "Hasher32",
            Width::U64 => "Hasher64",
            Width::U128 => "Hasher128",
        };
        Ident::new(name, zyn::Span::call_site())
    }

    /// 该宽度使用的 `TrHasTypeId` 常量名。
    fn id_const_(self) -> Ident {
        let name = match self {
            Width::U32 => "TYPE_ID_32",
            Width::U64 => "TYPE_ID_64",
            Width::U128 => "TYPE_ID_128",
        };
        Ident::new(name, zyn::Span::call_site())
    }

    /// 字段 ID 段落的字节数（framing 1 字节 + 宽度）。
    fn id_bytes_(self) -> usize {
        match self {
            Width::U32 => 4,
            Width::U64 => 8,
            Width::U128 => 16,
        }
    }
}

/// 把 schema 展开为规范片段序列。
fn segments_(schema: &TypeSchema) -> Vec<Segment> {
    match &schema.shape {
        TypeShape::Struct(struct_schema) => struct_segments_(schema, struct_schema),
        TypeShape::Enum(enum_schema) => {
            let mut out = vec![Segment::Tag("ENUM")];
            push_path_(schema, &mut out);
            let mut variants: Vec<_> = enum_schema.variants.iter().collect();
            variants.sort_by(|left, right| left.name.cmp(&right.name));
            out.push(Segment::U32(variants.len() as u32));
            for variant in variants {
                out.push(Segment::Str(variant.name.clone()));
                match &variant.shape {
                    VariantShape::Unit => out.push(Segment::Tag("VARIANT_UNIT")),
                    VariantShape::Newtype(element) => {
                        out.push(Segment::Tag("VARIANT_NEWTYPE"));
                        out.push(Segment::Id(element.ty.clone()));
                    }
                    VariantShape::Tuple(elements) => {
                        out.push(Segment::Tag("VARIANT_TUPLE"));
                        out.push(Segment::U32(elements.len() as u32));
                        for element in elements {
                            out.push(Segment::Id(element.ty.clone()));
                        }
                    }
                    VariantShape::Struct(struct_schema) => {
                        out.push(Segment::Tag("VARIANT_NAMED"));
                        let fields = participating_fields_(&struct_schema.fields);
                        out.push(Segment::U32(fields.len() as u32));
                        for field in fields {
                            out.push(Segment::Str(field.name.clone()));
                            out.push(Segment::Id(field.ty.clone()));
                        }
                    }
                }
            }
            out
        }
    }
}

/// struct 的片段序列。
///
/// 具名 struct 与 tuple struct 的 wire 形状不同（对象 vs 序列），因此用不同的
/// schema 标签；tuple struct 按位置取类型，不写字段名（与 enum tuple variant
/// 的规范输入一致）。
fn struct_segments_(schema: &TypeSchema, struct_schema: &StructSchema) -> Vec<Segment> {
    let fields = participating_fields_(&struct_schema.fields);
    if struct_schema.tuple_ {
        let mut out = vec![Segment::Tag("STRUCT_TUPLE")];
        push_path_(schema, &mut out);
        out.push(Segment::U32(fields.len() as u32));
        for field in fields {
            out.push(Segment::Id(field.ty.clone()));
        }
        return out;
    }
    let mut out = vec![Segment::Tag("STRUCT_NAMED")];
    push_path_(schema, &mut out);
    out.push(Segment::U32(fields.len() as u32));
    for field in fields {
        out.push(Segment::Str(field.name.clone()));
        out.push(Segment::Id(field.ty.clone()));
    }
    out
}

/// 返回参与线上的字段引用。
fn participating_fields_(fields: &[FieldSchema]) -> Vec<&FieldSchema> {
    fields.iter().filter(|field| participates_(field)).collect()
}

/// 写入 `module_path!()` 与 Rust 类型名。
fn push_path_(schema: &TypeSchema, out: &mut Vec<Segment>) {
    out.push(Segment::ModulePath);
    out.push(Segment::Str(ident_str_(&schema.ident)));
}

/// 生成指定宽度的 `Hasher` 调用序列。
fn hash_body_(segments: &[Segment], width: Width) -> TokenStream2 {
    let hasher = width.hasher_();
    let id_const = width.id_const_();
    let segment_len = segment_len_expr_(segments, width.id_bytes_());
    let mut body = quote! {
        let hasher = ::abs_denco::type_id::__private::#hasher::new(#segment_len);
    };
    for segment in segments {
        let step = match segment {
            Segment::Tag(name) => {
                let name = Ident::new(name, zyn::Span::call_site());
                quote! {
                    let hasher = hasher.u8(::abs_denco::type_id::__private::tags::#name);
                }
            }
            Segment::U32(value) => quote! {
                let hasher = hasher.u32(#value);
            },
            Segment::ModulePath => quote! {
                let hasher = hasher.str(::core::module_path!());
            },
            Segment::Str(value) => quote! {
                let hasher = hasher.str(#value);
            },
            Segment::Id(ty) => quote! {
                let hasher = hasher.id(
                    <#ty as ::abs_denco::type_id::TrHasTypeId>::#id_const
                );
            },
        };
        body.extend(step);
    }
    body.extend(quote! { hasher.finish() });
    body
}

/// 计算一个宽度下 segment 字节数的 const 表达式（不含 hasher 前缀）。
fn segment_len_expr_(segments: &[Segment], id_bytes: usize) -> TokenStream2 {
    let mut terms = Vec::new();
    for segment in segments {
        let term = match segment {
            Segment::Tag(_) => quote! { 2usize },
            Segment::U32(_) => quote! { 5usize },
            Segment::ModulePath => {
                quote! { (1usize + 4usize + ::core::module_path!().len()) }
            }
            Segment::Str(value) => {
                let len = 1 + 4 + value.len();
                quote! { #len }
            }
            Segment::Id(_) => {
                let len = 1 + id_bytes;
                quote! { #len }
            }
        };
        terms.push(term);
    }
    quote! { 0usize #( + #terms )* }
}

/// Rust ident 的字符串形式；去掉 raw identifier 前缀。
fn ident_str_(ident: &Ident) -> String {
    ident.to_string().trim_start_matches("r#").to_owned()
}

#[cfg(test)]
mod tests_ {
    use zyn::syn;

    use super::*;

    /// 解析一个派生输入为 schema。
    fn schema_(input: syn::DeriveInput) -> TypeSchema {
        crate::schema_::parse_schema_(&input).expect("测试输入必须能解析")
    }

    /// 把片段序列渲染为可比较的字符串。
    fn render_(segments: &[Segment]) -> Vec<String> {
        segments
            .iter()
            .map(|segment| match segment {
                Segment::Tag(name) => format!("tag:{name}"),
                Segment::U32(value) => format!("u32:{value}"),
                Segment::ModulePath => "path".to_owned(),
                Segment::Str(value) => format!("str:{value}"),
                Segment::Id(ty) => format!("id:{}", quote!(#ty)),
            })
            .collect()
    }

    /// 测试枚举变体顺序不影响片段序列（生成前按线上名排序）。
    /// Test that enum variant order does not affect the segment sequence.
    ///
    /// - 手段：解析变体顺序相反、类型名相同的两个枚举，渲染片段序列。
    /// - 判定：两个序列完全相同。
    /// - Means: parse two enums with the same ident and reversed variant order.
    /// - Verdict: the rendered segment sequences are identical.
    #[test]
    fn enum_variant_order_is_ignored_() {
        let left: syn::DeriveInput = syn::parse_quote! {
            enum Ordered {
                A,
                B(u8),
                C { x: u16 },
            }
        };
        let right: syn::DeriveInput = syn::parse_quote! {
            enum Ordered {
                C { x: u16 },
                B(u8),
                A,
            }
        };
        assert_eq!(
            render_(&segments_(&schema_(left))),
            render_(&segments_(&schema_(right)))
        );
    }

    /// 测试结构体字段顺序参与片段序列。
    /// Test that struct field order takes part in the segment sequence.
    ///
    /// - 手段：解析字段顺序相反的两个结构体。
    /// - 判定：两个序列不同。
    /// - Means: parse two structs with reversed field order.
    /// - Verdict: the two sequences differ.
    #[test]
    fn struct_field_order_matters_() {
        let left: syn::DeriveInput = syn::parse_quote! {
            struct Ordered {
                a: u8,
                b: u16,
            }
        };
        let right: syn::DeriveInput = syn::parse_quote! {
            struct Ordered {
                b: u16,
                a: u8,
            }
        };
        assert_ne!(
            render_(&segments_(&schema_(left))),
            render_(&segments_(&schema_(right)))
        );
    }

    /// 测试重命名与跳过进入片段序列，default/alias 不影响。
    /// Test that rename/skip affect the segments while default/alias do not.
    ///
    /// - 手段：渲染带 `rename` / `skip` / `default` / `alias` 的结构体。
    /// - 判定：出现重命名后的名字；完全跳过的字段不出现；default/alias 不新增片段。
    /// - Means: render a struct with rename/skip/default/alias.
    /// - Verdict: renamed names appear; skipped fields are absent; default/alias add nothing.
    #[test]
    fn attributes_change_segments_() {
        let input: syn::DeriveInput = syn::parse_quote! {
            struct Attributed {
                #[denco(rename = "x")]
                renamed: u8,
                #[denco(skip)]
                gone: u16,
                #[denco(default)]
                fallback: u32,
                #[denco(alias = "legacy")]
                aliased: u64,
            }
        };
        let rendered = render_(&segments_(&schema_(input)));
        assert!(rendered.contains(&"str:x".to_owned()));
        assert!(!rendered.iter().any(|item| item == "str:gone"));
        assert!(rendered.contains(&"str:fallback".to_owned()));
        assert!(rendered.contains(&"str:aliased".to_owned()));
        assert!(!rendered.iter().any(|item| item == "str:legacy"));
    }

    /// 测试 tuple struct 使用独立 schema 标签且不写字段名。
    /// Test that tuple structs use the dedicated schema tag and omit field names.
    ///
    /// - 手段：分别解析 `struct Pair(u8, u16)` 与把字段 rename 成 `"0"`/`"1"` 的
    ///   具名结构体，渲染片段序列。
    /// - 判定：tuple struct 出现 `tag:STRUCT_TUPLE` 且不含任何 `str:` 片段；具名
    ///   结构体仍是 `tag:STRUCT_NAMED`；两个序列不同（wire 形状不同不能撞指纹）。
    /// - Means: parse `struct Pair(u8, u16)` and a named struct whose fields are
    ///   renamed to `"0"`/`"1"`, then render both segment sequences.
    /// - Verdict: the tuple struct renders `tag:STRUCT_TUPLE` with no `str:` segment,
    ///   the named struct keeps `tag:STRUCT_NAMED`, and the sequences differ.
    #[test]
    fn tuple_struct_uses_distinct_tag_() {
        let tuple: syn::DeriveInput = syn::parse_quote! {
            struct Pair(u8, u16);
        };
        let named: syn::DeriveInput = syn::parse_quote! {
            struct Pair {
                #[denco(rename = "0")]
                first: u8,
                #[denco(rename = "1")]
                second: u16,
            }
        };
        let tuple_rendered = render_(&segments_(&schema_(tuple)));
        let named_rendered = render_(&segments_(&schema_(named)));
        assert!(tuple_rendered.contains(&"tag:STRUCT_TUPLE".to_owned()));
        assert!(
            !tuple_rendered
                .iter()
                .any(|item| item == "str:0" || item == "str:1")
        );
        assert!(named_rendered.contains(&"tag:STRUCT_NAMED".to_owned()));
        assert!(named_rendered.iter().any(|item| item == "str:0"));
        assert!(named_rendered.iter().any(|item| item == "str:1"));
        assert_ne!(tuple_rendered, named_rendered);
    }

    /// 测试 tuple struct 的 skip / PhantomData 字段不参与片段序列。
    /// Test that skipped and `PhantomData` tuple fields stay out of the segments.
    ///
    /// - 手段：解析带 `#[denco(skip)]` 与 `PhantomData` 字段的 tuple struct。
    /// - 判定：参与字段数为 1，只出现 `u8` 的类型片段。
    /// - Means: parse a tuple struct with a skipped field and a `PhantomData` field.
    /// - Verdict: the participating count is 1 and only the `u8` type segment appears.
    #[test]
    fn tuple_struct_skips_non_wire_fields_() {
        let input: syn::DeriveInput = syn::parse_quote! {
            struct Partial(u8, #[denco(skip)] u16, core::marker::PhantomData<u32>);
        };
        let rendered = render_(&segments_(&schema_(input)));
        assert!(rendered.contains(&"u32:1".to_owned()));
        assert!(rendered.contains(&"id:u8".to_owned()));
        assert!(!rendered.contains(&"id:u16".to_owned()));
        assert!(!rendered.contains(&"id:u32".to_owned()));
    }

    /// 测试展开结果同时包含三个宽度与三个原生 hasher。
    /// Test that the expansion contains all three widths and three native hashers.
    ///
    /// - 手段：展开一个普通结构体并检查 token 文本。
    /// - 判定：同时出现 `TYPE_ID_128/64/32` 与 `Hasher128/64/32`。
    /// - Means: expand a plain struct and inspect the token text.
    /// - Verdict: all three `TYPE_ID_*` consts and all three hashers appear.
    #[test]
    fn expansion_contains_three_widths_() {
        let input: syn::DeriveInput = syn::parse_quote! {
            struct Sample {
                a: u8,
            }
        };
        let tokens = expand_(&schema_(input)).to_string();
        for name in [
            "TYPE_ID_128",
            "TYPE_ID_64",
            "TYPE_ID_32",
            "Hasher128",
            "Hasher64",
            "Hasher32",
        ] {
            assert!(tokens.contains(name), "缺少 {name}");
        }
    }
}
