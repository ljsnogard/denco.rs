//! derive 输入解析：把用户类型 + `#[denco(...)]` 属性解析成格式无关的 schema。
//!
//! 本模块只做「Rust 类型/属性 → schema」的翻译，不生成任何代码：
//!
//! - struct：具名字段；字段 presence（required / optional / default / skip）、
//!   wire 形态（leaf / leaf 序列 / 嵌套用户类型）与规范名/别名/tag；
//! - enum：unit / newtype / tuple / struct 四种 variant；
//! - tag：显式 tag 优先，其余按 FNV-1a32 + 截断 + salt rehash 解决碰撞。
//!
//! 生成侧消费者见 `decode_` / `encode_`。

use zyn::{
    proc_macro2::TokenStream as TokenStream2,
    quote::quote,
    syn::{
        Attribute, Data, DeriveInput, Error, Field, Fields, GenericArgument, Ident, LitInt, LitStr,
        PathArguments, Result, Type, meta::ParseNestedMeta,
    },
};

/// 类型级 tag 宽度（与 `abs_denco::message::TagWidth` 对应）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SchemaTagWidth {
    U16,
    U32,
}

impl SchemaTagWidth {
    /// 截断 tag 用的掩码。
    pub(crate) fn mask(self) -> u32 {
        match self {
            SchemaTagWidth::U16 => 0xffffu32,
            SchemaTagWidth::U32 => 0xffff_ffffu32,
        }
    }

    /// 生成 `TagWidth` 的值表达式。
    pub(crate) fn tokens(self) -> TokenStream2 {
        match self {
            SchemaTagWidth::U16 => quote!(::abs_denco::message::TagWidth::U16),
            SchemaTagWidth::U32 => quote!(::abs_denco::message::TagWidth::U32),
        }
    }
}

/// leaf 的语义种类（只覆盖 derive 识别的 Rust 标量/字符串/字节串）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeafKind {
    U8,
    U16,
    U32,
    U64,
    U128,
    I8,
    I16,
    I32,
    I64,
    I128,
    F32,
    F64,
    Bool,
    Char,
    Unit,
    String,
    Bytes,
}

impl LeafKind {
    /// 生成 `TokenKind` 的值表达式。
    pub(crate) fn token_kind(self) -> TokenStream2 {
        match self {
            LeafKind::U8 => quote!(::abs_denco::message::TokenKind::U8),
            LeafKind::U16 => quote!(::abs_denco::message::TokenKind::U16),
            LeafKind::U32 => quote!(::abs_denco::message::TokenKind::U32),
            LeafKind::U64 => quote!(::abs_denco::message::TokenKind::U64),
            LeafKind::U128 => quote!(::abs_denco::message::TokenKind::U128),
            LeafKind::I8 => quote!(::abs_denco::message::TokenKind::I8),
            LeafKind::I16 => quote!(::abs_denco::message::TokenKind::I16),
            LeafKind::I32 => quote!(::abs_denco::message::TokenKind::I32),
            LeafKind::I64 => quote!(::abs_denco::message::TokenKind::I64),
            LeafKind::I128 => quote!(::abs_denco::message::TokenKind::I128),
            LeafKind::F32 => quote!(::abs_denco::message::TokenKind::F32),
            LeafKind::F64 => quote!(::abs_denco::message::TokenKind::F64),
            LeafKind::Bool => quote!(::abs_denco::message::TokenKind::Bool),
            LeafKind::Char => quote!(::abs_denco::message::TokenKind::Char),
            LeafKind::Unit => quote!(::abs_denco::message::TokenKind::Unit),
            LeafKind::String => quote!(::abs_denco::message::TokenKind::String),
            LeafKind::Bytes => quote!(::abs_denco::message::TokenKind::Bytes),
        }
    }

    /// 生成 `ValueRef` 对应载荷变体的值表达式前缀（需要载荷表达式作参数）。
    ///
    /// `Unit` 的载荷是 `Null`，调用方应直接使用 `ValueRef::Null`。
    pub(crate) fn value_variant(self) -> TokenStream2 {
        match self {
            LeafKind::U8 => quote!(::abs_denco::message::ValueRef::U8),
            LeafKind::U16 => quote!(::abs_denco::message::ValueRef::U16),
            LeafKind::U32 => quote!(::abs_denco::message::ValueRef::U32),
            LeafKind::U64 => quote!(::abs_denco::message::ValueRef::U64),
            LeafKind::U128 => quote!(::abs_denco::message::ValueRef::U128),
            LeafKind::I8 => quote!(::abs_denco::message::ValueRef::I8),
            LeafKind::I16 => quote!(::abs_denco::message::ValueRef::I16),
            LeafKind::I32 => quote!(::abs_denco::message::ValueRef::I32),
            LeafKind::I64 => quote!(::abs_denco::message::ValueRef::I64),
            LeafKind::I128 => quote!(::abs_denco::message::ValueRef::I128),
            LeafKind::F32 => quote!(::abs_denco::message::ValueRef::F32),
            LeafKind::F64 => quote!(::abs_denco::message::ValueRef::F64),
            LeafKind::Bool => quote!(::abs_denco::message::ValueRef::Bool),
            LeafKind::Char => quote!(::abs_denco::message::ValueRef::Char),
            LeafKind::String => quote!(::abs_denco::message::ValueRef::String),
            LeafKind::Bytes => quote!(::abs_denco::message::ValueRef::Bytes),
            LeafKind::Unit => quote!(::abs_denco::message::ValueRef::Null),
        }
    }
}

/// owned 切片容器种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnedSliceContainer {
    /// `Box<[T], A>`。
    Box,
    /// `Rc<[T], A>`。
    Rc,
    /// `Arc<[T], A>`。
    Arc,
}

/// 字段在 wire 上的形态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WireShape {
    /// 单个叶子值。
    Leaf(LeafKind),
    /// 未知长度序列，元素是 leaf（`Vec<T>` / `Vec<Option<T>>`）。
    VecLeaf {
        /// 元素 kind。
        kind: LeafKind,
        /// 元素类型是否 `Option<T>`（元素位置接受显式 null）。
        elem_optional: bool,
    },
    /// 未知长度序列，元素是已派生用户类型（`Vec<Inner>` /
    /// `Vec<Option<Inner>>`）。
    VecUser {
        /// 元素类型是否 `Option<Inner>`（元素位置接受容器显式 null）。
        elem_optional: bool,
    },
    /// 定长数组 `[T; N]`，元素是 leaf。wire 上是定长数组。
    ArrayLeaf {
        /// 元素 kind。
        kind: LeafKind,
        /// 数组长度（要求字面量，生成物用常量长度填充）。
        len: usize,
    },
    /// 切片 `&[T]` / `&mut [T]`，元素是 leaf。P2 只支持**编码**（借用输入），
    /// 解码需要 arena/借用输出（P3）。
    SliceLeaf {
        /// 元素 kind。
        kind: LeafKind,
    },
    /// `&[u8]` / `&mut [u8]`：编码为 Bytes（JSON 数字数组 / MP bin），与
    /// `Vec<u8>` 的约定一致。只支持编码（解码属 P3）。
    SliceBytes,
    /// owned 切片容器 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>`（元素 leaf；
    /// `T = u8` 时映射 Bytes）。
    OwnedSlice {
        /// 容器种类。
        container: OwnedSliceContainer,
        /// 元素 kind（`u8` 元素为 `Bytes`）。
        kind: LeafKind,
    },
    /// 嵌套用户类型（子状态机由 derive 生成的 `denco_decoder`/`denco_encoder`
    /// 提供）。
    UserType,
}

/// 字段 presence。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Presence {
    /// 必须出现（缺失报 `MissingField`）。
    Required,
    /// 字段类型是 `Option<T>`（Absent 时缺省、Null 时可写 null）。
    Optional,
    /// `#[denco(default)]`：可缺省，缺省填 `Default::default()`；编码总是写出。
    Default,
    /// `#[denco(skip)]`：不在 wire 上出现，值为 `Default::default()`。
    Skipped,
}

/// 单个字段的 schema。
pub(crate) struct FieldSchema {
    /// 字段标识符。
    pub ident: Ident,
    /// 字段的 Rust 类型（生成槽类型/用户值访问用）。
    pub ty: Type,
    /// 规范名（rename 后）。
    pub name: String,
    /// 解码时额外接受的别名。
    pub aliases: Vec<String>,
    /// 最终 tag（显式或 FNV-1a32 + rehash 计算）。
    pub tag: u32,
    /// presence。
    pub presence: Presence,
    /// wire 形态。
    pub wire: WireShape,
    /// 字段在声明顺序中的下标。
    pub index: usize,
}

/// struct 字段表。
pub(crate) struct StructSchema {
    /// 字段（含 `skip` 字段；生成侧按 presence 过滤）。
    pub fields: Vec<FieldSchema>,
}

/// enum payload 中的一个元素（newtype 单值 / tuple 元素）。
pub(crate) struct PayloadElement {
    /// 元素 Rust 类型（槽与用户值访问用）。
    pub ty: Type,
    /// wire 形态。
    pub wire: WireShape,
}

/// enum variant 的 payload 形态。
///
/// 该枚举只在宏展开期短暂存在（解析后立即转 token 流），变体大小差异没有运行时
/// 意义，因此允许 `large_enum_variant`。
#[allow(clippy::large_enum_variant)]
pub(crate) enum VariantShape {
    /// `Variant`（unit）。wire 上是 `[tag, nil]`。
    Unit,
    /// `Variant(T)`（newtype）。wire 上是 `[tag, value]`（`T = Vec<leaf>` 时
    /// value 是数组）。
    Newtype(PayloadElement),
    /// `Variant(T0, T1, ...)`（tuple）。wire 上是 `[tag, [v0, v1, ...]]`。
    Tuple(Vec<PayloadElement>),
    /// `Variant { a: T, ... }`（struct）。wire 上是 `[tag, {field: value}]`。
    Struct(StructSchema),
}

/// 单个 enum variant。
pub(crate) struct VariantSchema {
    /// variant 标识符。
    pub ident: Ident,
    /// variant 规范名（rename 后）。
    pub name: String,
    /// 解码时额外接受的名字。
    pub aliases: Vec<String>,
    /// variant tag。
    pub tag: u32,
    /// payload 形态。
    pub shape: VariantShape,
}

/// enum 的 variant 表。
pub(crate) struct EnumSchema {
    /// variant 列表。
    pub variants: Vec<VariantSchema>,
}

/// 用户类型整体 schema。
pub(crate) enum TypeShape {
    /// 具名字段 struct。
    Struct(StructSchema),
    /// enum。
    Enum(EnumSchema),
}

/// derive 解析结果。
pub(crate) struct TypeSchema {
    /// 用户类型名。
    pub ident: Ident,
    /// 用户类型的生命周期参数（P2 起允许；类型/const 参数仍拒绝）。
    pub lifetimes: Vec<zyn::syn::LifetimeParam>,
    /// 类型级 tag 宽度。
    pub tag_width: SchemaTagWidth,
    /// 解码入口方法名。
    pub decoder_name: Ident,
    /// 编码入口方法名。
    pub encoder_name: Ident,
    /// 类型形态。
    pub shape: TypeShape,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 属性解析
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 类型级 `#[denco(...)]` 属性。
struct TypeAttrs {
    tag_width: SchemaTagWidth,
    decoder_name: Option<Ident>,
    encoder_name: Option<Ident>,
}

/// 字段/variant 级 `#[denco(...)]` 属性。
struct FieldAttrs {
    rename: Option<String>,
    aliases: Vec<String>,
    tag: Option<u32>,
    default: bool,
    skip: bool,
}

/// 逐项解析 `#[denco(...)]` 属性列表。
fn for_each_denco_attr_(
    attrs: &[Attribute],
    mut visit: impl FnMut(ParseNestedMeta<'_>) -> Result<()>,
) -> Result<()> {
    for attr in attrs {
        if !attr.path().is_ident("denco") {
            continue;
        }
        attr.parse_nested_meta(&mut visit)?;
    }
    Ok(())
}

/// 解析类型级属性。
fn type_attrs_(attrs: &[Attribute]) -> Result<TypeAttrs> {
    let mut out = TypeAttrs {
        tag_width: SchemaTagWidth::U16,
        decoder_name: None,
        encoder_name: None,
    };
    for_each_denco_attr_(attrs, |meta| {
        if meta.path.is_ident("tag_width") {
            let text: LitStr = meta.value()?.parse()?;
            out.tag_width = match text.value().as_str() {
                "u16" => SchemaTagWidth::U16,
                "u32" => SchemaTagWidth::U32,
                other => {
                    return Err(meta.error(format!(
                        "未知的 tag_width = \"{other}\"；只支持 \"u16\" 或 \"u32\""
                    )));
                }
            };
        } else if meta.path.is_ident("decoder") {
            let text: LitStr = meta.value()?.parse()?;
            out.decoder_name = Some(Ident::new(&text.value(), text.span()));
        } else if meta.path.is_ident("encoder") {
            let text: LitStr = meta.value()?.parse()?;
            out.encoder_name = Some(Ident::new(&text.value(), text.span()));
        } else {
            return Err(meta.error("未知的类型级 denco 属性"));
        }
        Ok(())
    })?;
    Ok(out)
}

/// 解析字段级属性。
fn field_attrs_(attrs: &[Attribute]) -> Result<FieldAttrs> {
    let mut out = FieldAttrs {
        rename: None,
        aliases: Vec::new(),
        tag: None,
        default: false,
        skip: false,
    };
    for_each_denco_attr_(attrs, |meta| {
        if meta.path.is_ident("rename") {
            let text: LitStr = meta.value()?.parse()?;
            out.rename = Some(text.value());
        } else if meta.path.is_ident("alias") {
            let text: LitStr = meta.value()?.parse()?;
            out.aliases.push(text.value());
        } else if meta.path.is_ident("tag") {
            let value: LitInt = meta.value()?.parse()?;
            out.tag = Some(value.base10_parse()?);
        } else if meta.path.is_ident("default") {
            out.default = true;
        } else if meta.path.is_ident("skip") {
            out.skip = true;
        } else {
            return Err(meta.error("未知的字段级 denco 属性"));
        }
        Ok(())
    })?;
    if out.default && out.skip {
        return Err(Error::new(
            zyn::proc_macro2::Span::call_site(),
            "#[denco(default)] 与 #[denco(skip)] 不能同时使用",
        ));
    }
    Ok(out)
}

/// 规范化字段名：去掉原始标识符前缀 `r#`。
fn canonical_name_(ident: &Ident) -> String {
    ident.to_string().trim_start_matches("r#").to_owned()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// tag 计算
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// FNV-1a32 的初值。
const FNV1A32_OFFSET: u32 = 0x811c_9dc5u32;
/// FNV-1a32 的质数。
const FNV1A32_PRIME: u32 = 0x0100_0193u32;

/// 在已有 hash 上继续吸收字节。
fn fnv1a32_update_(hash: u32, bytes: &[u8]) -> u32 {
    let mut hash = hash;
    for &byte in bytes {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(FNV1A32_PRIME);
    }
    hash
}

/// 计算字符串的 FNV-1a32。
fn fnv1a32_(bytes: &[u8]) -> u32 {
    fnv1a32_update_(FNV1A32_OFFSET, bytes)
}

/// 按设计文档 §4.3.1 解析一组名字的 tag。
///
/// 显式 tag 先占位；其余名字按声明顺序取 `FNV-1a32(name) & mask`，碰撞时用
/// `FNV-1a32(name || 0x1F || salt_be32)` 重哈希（salt 从 1 递增）。
fn resolve_tags_(
    width: SchemaTagWidth,
    names: &[String],
    explicit: &[Option<u32>],
) -> Result<Vec<u32>> {
    let mask = width.mask();
    let mut assigned: Vec<Option<u32>> = vec![None; names.len()];
    // 1) 显式 tag 先占位。
    for (index, tag) in explicit.iter().enumerate() {
        let Some(tag) = *tag else { continue };
        if tag > mask {
            return Err(Error::new(
                zyn::proc_macro2::Span::call_site(),
                format!("显式 tag {tag} 超出 tag_width 值域（最大 {mask}）"),
            ));
        }
        for (other_index, other) in assigned.iter().enumerate() {
            if other_index != index && *other == Some(tag) {
                return Err(Error::new(
                    zyn::proc_macro2::Span::call_site(),
                    format!("显式 tag {tag} 重复"),
                ));
            }
        }
        assigned[index] = Some(tag);
    }
    // 2) 其余按声明顺序计算 + rehash。
    for index in 0usize..names.len() {
        if assigned[index].is_some() {
            continue;
        }
        let base = fnv1a32_(names[index].as_bytes());
        let mut salt = 0u32;
        let candidate = loop {
            let candidate = if salt == 0u32 {
                base & mask
            } else {
                let hash = fnv1a32_update_(base, &[0x1fu8]);
                fnv1a32_update_(hash, &salt.to_be_bytes()) & mask
            };
            if !assigned.contains(&Some(candidate)) {
                break candidate;
            }
            salt = salt
                .checked_add(1u32)
                .ok_or_else(|| Error::new(zyn::proc_macro2::Span::call_site(), "tag 值域耗尽"))?;
        };
        assigned[index] = Some(candidate);
    }
    Ok(assigned
        .into_iter()
        .map(|tag| tag.unwrap_or_default())
        .collect())
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 类型分析
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 取路径类型最后一段的名字。
fn path_last_ident_(ty: &Type) -> Option<&Ident> {
    match ty {
        Type::Path(path) => path.path.segments.last().map(|segment| &segment.ident),
        _ => None,
    }
}

/// 取路径类型最后一段的泛型实参（仅类型实参）。
fn path_type_args_(ty: &Type) -> Option<Vec<&Type>> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return Some(Vec::new());
    };
    let mut out = Vec::new();
    for arg in &args.args {
        match arg {
            GenericArgument::Type(ty) => out.push(ty),
            _ => return None,
        }
    }
    Some(out)
}

/// 判断类型是否为 `u8`。
fn is_u8_(ty: &Type) -> bool {
    matches!(path_last_ident_(ty), Some(ident) if ident == "u8")
}

/// 把简单路径类型识别成 leaf kind。
fn leaf_kind_(ty: &Type) -> Option<LeafKind> {
    let ident = path_last_ident_(ty)?;
    let kind = match ident.to_string().as_str() {
        "u8" => LeafKind::U8,
        "u16" => LeafKind::U16,
        "u32" => LeafKind::U32,
        "u64" => LeafKind::U64,
        "u128" => LeafKind::U128,
        "i8" => LeafKind::I8,
        "i16" => LeafKind::I16,
        "i32" => LeafKind::I32,
        "i64" => LeafKind::I64,
        "i128" => LeafKind::I128,
        "f32" => LeafKind::F32,
        "f64" => LeafKind::F64,
        "bool" => LeafKind::Bool,
        "char" => LeafKind::Char,
        "String" => LeafKind::String,
        _ => return None,
    };
    Some(kind)
}

/// 字段类型分析结果：外层是否 `Option` + 内层 wire 形态。
struct AnalyzedType {
    optional: bool,
    wire: WireShape,
}

/// 分析字段/元素类型。
fn analyze_type_(ty: &Type) -> Result<AnalyzedType> {
    // `()`（unit）
    if let Type::Tuple(tuple) = ty
        && tuple.elems.is_empty()
    {
        return Ok(AnalyzedType {
            optional: false,
            wire: WireShape::Leaf(LeafKind::Unit),
        });
    }
    // 定长数组 `[T; N]`（元素 leaf；用户类型元素属 P2c 后续）。
    if let Type::Array(array) = ty {
        let element = analyze_type_(&array.elem)?;
        if element.optional {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持 Option<...> 作为数组元素",
            ));
        }
        let kind = match element.wire {
            WireShape::Leaf(kind) => kind,
            _ => {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持用户类型作为数组元素（P2c 后续）",
                ));
            }
        };
        let len = match &array.len {
            zyn::syn::Expr::Lit(lit) => match &lit.lit {
                zyn::syn::Lit::Int(int) => int.base10_parse::<usize>()?,
                _ => {
                    return Err(Error::new_spanned(
                        &array.len,
                        "denco derive 的数组长度只支持整数字面量",
                    ));
                }
            },
            _ => {
                return Err(Error::new_spanned(
                    &array.len,
                    "denco derive 的数组长度只支持整数字面量",
                ));
            }
        };
        return Ok(AnalyzedType {
            optional: false,
            wire: WireShape::ArrayLeaf { kind, len },
        });
    }
    // 切片 `&[T]` / `&mut [T]`：P2 只支持编码（解码属 P3 arena/借用输出）。
    if let Type::Reference(reference) = ty
        && let Type::Slice(slice) = &*reference.elem
    {
        {
            if is_u8_(&slice.elem) {
                return Ok(AnalyzedType {
                    optional: false,
                    wire: WireShape::SliceBytes,
                });
            }
            let element = analyze_type_(&slice.elem)?;
            if element.optional {
                return Err(Error::new_spanned(
                    ty,
                    "denco derive 暂不支持 Option<...> 作为切片元素",
                ));
            }
            let kind = match element.wire {
                WireShape::Leaf(kind) => kind,
                _ => {
                    return Err(Error::new_spanned(
                        ty,
                        "denco derive 暂不支持用户类型作为切片元素（P2c 后续）",
                    ));
                }
            };
            return Ok(AnalyzedType {
                optional: false,
                wire: WireShape::SliceLeaf { kind },
            });
        }
    }
    let Some(ident) = path_last_ident_(ty) else {
        return Err(Error::new_spanned(
            ty,
            "denco derive 不支持该类型；支持标量、String、Vec<leaf>、Vec<Option<leaf>>、Option<leaf> 与已派生用户类型",
        ));
    };
    let args = path_type_args_(ty)
        .ok_or_else(|| Error::new_spanned(ty, "denco derive 暂不支持带非类型泛型实参的类型"))?;
    // Option<T>：外层 optional。
    if ident == "Option" {
        let [inner] = args.as_slice() else {
            return Err(Error::new_spanned(ty, "Option 必须恰好有一个类型实参"));
        };
        let inner_analyzed = analyze_type_(inner)?;
        if inner_analyzed.optional {
            return Err(Error::new_spanned(
                ty,
                "denco derive 暂不支持 Option<Option<T>>（三态表示仍待定）",
            ));
        }
        let wire = match inner_analyzed.wire {
            WireShape::VecLeaf {
                kind,
                elem_optional,
            } => WireShape::VecLeaf {
                kind,
                elem_optional,
            },
            other => other,
        };
        return Ok(AnalyzedType {
            optional: true,
            wire,
        });
    }
    // Vec<T>：u8 走 Bytes；其余 leaf 走序列；Option<leaf> 元素允许 null。
    if ident == "Vec" {
        let Some(first) = args.first() else {
            return Err(Error::new_spanned(ty, "Vec 必须至少有一个类型实参"));
        };
        if is_u8_(first) {
            return Ok(AnalyzedType {
                optional: false,
                wire: WireShape::Leaf(LeafKind::Bytes),
            });
        }
        if args.len() != 1usize {
            return Err(Error::new_spanned(
                ty,
                "denco derive 的 Vec 只支持默认分配器与一个元素类型",
            ));
        }
        let element = analyze_type_(first)?;
        return match (element.optional, element.wire) {
            (true, WireShape::Leaf(kind)) => Ok(AnalyzedType {
                optional: false,
                wire: WireShape::VecLeaf {
                    kind,
                    elem_optional: true,
                },
            }),
            (false, WireShape::Leaf(kind)) => Ok(AnalyzedType {
                optional: false,
                wire: WireShape::VecLeaf {
                    kind,
                    elem_optional: false,
                },
            }),
            (elem_optional, WireShape::UserType) => Ok(AnalyzedType {
                optional: false,
                wire: WireShape::VecUser { elem_optional },
            }),
            _ => Err(Error::new_spanned(
                ty,
                "denco derive 的 Vec 元素只支持 leaf 或已派生用户类型",
            )),
        };
    }
    // owned 切片容器 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>`。
    if matches!(ident.to_string().as_str(), "Box" | "Rc" | "Arc") {
        let container = match ident.to_string().as_str() {
            "Box" => OwnedSliceContainer::Box,
            "Rc" => OwnedSliceContainer::Rc,
            _ => OwnedSliceContainer::Arc,
        };
        let Some(first) = args.first() else {
            return Err(Error::new_spanned(ty, "Box/Rc/Arc 必须至少有一个类型实参"));
        };
        let Type::Slice(slice) = first else {
            return Err(Error::new_spanned(
                ty,
                "denco derive 的 Box/Rc/Arc 只支持切片容器 Box<[T], A> / Rc<[T], A> / Arc<[T], A>",
            ));
        };
        let kind = if is_u8_(&slice.elem) {
            LeafKind::Bytes
        } else {
            match leaf_kind_(&slice.elem) {
                Some(kind) => kind,
                None => {
                    return Err(Error::new_spanned(
                        ty,
                        "denco derive 暂不支持用户类型作为 owned 切片容器元素（P2c 后续）",
                    ));
                }
            }
        };
        return Ok(AnalyzedType {
            optional: false,
            wire: WireShape::OwnedSlice { container, kind },
        });
    }
    // 标量 / String。
    if let Some(kind) = leaf_kind_(ty) {
        return Ok(AnalyzedType {
            optional: false,
            wire: WireShape::Leaf(kind),
        });
    }
    // 其余视为已派生用户类型；拒绝带泛型实参的用户类型。
    if !args.is_empty() {
        return Err(Error::new_spanned(
            ty,
            "denco derive 暂不支持泛型用户类型作为字段",
        ));
    }
    Ok(AnalyzedType {
        optional: false,
        wire: WireShape::UserType,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// struct / enum 解析
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 解析具名字段列表为 `StructSchema`。
fn struct_schema_(fields: &Fields, width: SchemaTagWidth, owner: &Ident) -> Result<StructSchema> {
    let Fields::Named(named) = fields else {
        return Err(Error::new_spanned(
            owner,
            "denco derive 目前只支持具名字段 struct；tuple struct 暂不支持",
        ));
    };
    let mut parsed: Vec<(Field, FieldAttrs, AnalyzedType)> = Vec::new();
    for field in &named.named {
        let attrs = field_attrs_(&field.attrs)?;
        let analyzed = analyze_type_(&field.ty)?;
        parsed.push((field.clone(), attrs, analyzed));
    }
    let names: Vec<String> = parsed
        .iter()
        .map(|(field, attrs, _)| {
            let ident = field.ident.as_ref().expect("具名字段必有 ident");
            attrs
                .rename
                .clone()
                .unwrap_or_else(|| canonical_name_(ident))
        })
        .collect();
    let explicit: Vec<Option<u32>> = parsed
        .iter()
        .map(|(_, attrs, _)| if attrs.skip { None } else { attrs.tag })
        .collect();
    // skip 字段不参与 tag 分配与碰撞检测。
    let mut tag_names: Vec<String> = Vec::new();
    let mut tag_explicit: Vec<Option<u32>> = Vec::new();
    let mut tag_index_to_field: Vec<usize> = Vec::new();
    for (index, (_, attrs, _)) in parsed.iter().enumerate() {
        if attrs.skip {
            continue;
        }
        tag_names.push(names[index].clone());
        tag_explicit.push(explicit[index]);
        tag_index_to_field.push(index);
    }
    let resolved = resolve_tags_(width, &tag_names, &tag_explicit)?;
    let mut tags: Vec<u32> = vec![0u32; parsed.len()];
    for (slot, index) in tag_index_to_field.iter().enumerate() {
        tags[*index] = resolved[slot];
    }
    let mut fields = Vec::with_capacity(parsed.len());
    for (index, (field, attrs, analyzed)) in parsed.into_iter().enumerate() {
        let ident = field.ident.clone().expect("具名字段必有 ident");
        let presence = if attrs.skip {
            Presence::Skipped
        } else if attrs.default {
            Presence::Default
        } else if analyzed.optional {
            Presence::Optional
        } else {
            Presence::Required
        };
        fields.push(FieldSchema {
            ident,
            ty: field.ty.clone(),
            name: names[index].clone(),
            aliases: attrs.aliases,
            tag: tags[index],
            presence,
            wire: analyzed.wire,
            index,
        });
    }
    Ok(StructSchema { fields })
}

/// 解析 enum variant 列表为 `EnumSchema`。
fn enum_schema_(
    variants: &zyn::syn::punctuated::Punctuated<zyn::syn::Variant, zyn::syn::Token![,]>,
    width: SchemaTagWidth,
    owner: &Ident,
) -> Result<EnumSchema> {
    let mut parsed = Vec::new();
    for variant in variants {
        let attrs = field_attrs_(&variant.attrs)?;
        let shape = match &variant.fields {
            Fields::Unit => VariantShape::Unit,
            Fields::Unnamed(unnamed) => {
                let mut elements = Vec::new();
                for field in &unnamed.unnamed {
                    let analyzed = analyze_type_(&field.ty)?;
                    if analyzed.optional {
                        return Err(Error::new_spanned(
                            &field.ty,
                            "denco derive 暂不支持 Option<...> 作为 enum payload 元素",
                        ));
                    }
                    elements.push(PayloadElement {
                        ty: field.ty.clone(),
                        wire: analyzed.wire,
                    });
                }
                match elements.len() {
                    0usize => {
                        return Err(Error::new_spanned(
                            variant,
                            "denco derive 不支持零字段 tuple variant",
                        ));
                    }
                    1usize => {
                        let element = elements.into_iter().next().expect("长度已检查");
                        VariantShape::Newtype(element)
                    }
                    _ => VariantShape::Tuple(elements),
                }
            }
            Fields::Named(named) => {
                let schema = struct_schema_(&Fields::Named(named.clone()), width, owner)?;
                VariantShape::Struct(schema)
            }
        };
        if attrs.default || attrs.skip {
            return Err(Error::new_spanned(
                variant,
                "denco derive 的 #[denco(default)] / #[denco(skip)] 只适用于 struct 字段",
            ));
        }
        let name = attrs
            .rename
            .clone()
            .unwrap_or_else(|| canonical_name_(&variant.ident));
        parsed.push((variant, attrs, name, shape));
    }
    let names: Vec<String> = parsed.iter().map(|(_, _, name, _)| name.clone()).collect();
    let explicit: Vec<Option<u32>> = parsed.iter().map(|(_, attrs, _, _)| attrs.tag).collect();
    let resolved = resolve_tags_(width, &names, &explicit)?;
    let mut variants = Vec::with_capacity(parsed.len());
    for (index, (variant, _attrs, name, shape)) in parsed.into_iter().enumerate() {
        variants.push(VariantSchema {
            ident: variant.ident.clone(),
            name,
            aliases: _attrs.aliases,
            tag: resolved[index],
            shape,
        });
    }
    Ok(EnumSchema { variants })
}

/// 解析 `derive` 输入。
pub(crate) fn parse_schema_(input: &DeriveInput) -> Result<TypeSchema> {
    let mut lifetimes: Vec<zyn::syn::LifetimeParam> = Vec::new();
    for param in &input.generics.params {
        match param {
            zyn::syn::GenericParam::Lifetime(lifetime) => lifetimes.push(lifetime.clone()),
            _ => {
                return Err(Error::new_spanned(
                    param,
                    "denco derive 暂只支持生命周期泛型参数（类型/const 参数尚未支持）",
                ));
            }
        }
    }
    let attrs = type_attrs_(&input.attrs)?;
    let shape = match &input.data {
        Data::Struct(data) => {
            TypeShape::Struct(struct_schema_(&data.fields, attrs.tag_width, &input.ident)?)
        }
        Data::Enum(data) => {
            TypeShape::Enum(enum_schema_(&data.variants, attrs.tag_width, &input.ident)?)
        }
        Data::Union(_) => {
            return Err(Error::new_spanned(
                &input.ident,
                "denco derive 不支持 union",
            ));
        }
    };
    let decoder_name = attrs
        .decoder_name
        .unwrap_or_else(|| Ident::new("denco_decoder", input.ident.span()));
    let encoder_name = attrs
        .encoder_name
        .unwrap_or_else(|| Ident::new("denco_encoder", input.ident.span()));
    Ok(TypeSchema {
        ident: input.ident.clone(),
        lifetimes,
        tag_width: attrs.tag_width,
        decoder_name,
        encoder_name,
        shape,
    })
}

/// 取嵌套用户类型本身（剥掉外层 `Option<...>`）。
///
/// 字段类型是 `Option<Inner>` 时，子机的 `Output` 与构造入口都属于 `Inner`，
/// 而不是 `Option<Inner>`。
pub(crate) fn inner_user_ty_(ty: &Type) -> Type {
    let Type::Path(path) = ty else {
        return ty.clone();
    };
    let Some(segment) = path.path.segments.last() else {
        return ty.clone();
    };
    if segment.ident != "Option" {
        return ty.clone();
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return ty.clone();
    };
    for arg in &args.args {
        if let GenericArgument::Type(inner) = arg {
            return inner.clone();
        }
    }
    ty.clone()
}

/// 取序列字段的元素用户类型（剥掉外层 `Option<...>` / `Vec<...>`）。
///
/// 适用于 `Vec<Inner>`、`Vec<Option<Inner>>`、`Option<Vec<Inner>>`、
/// `Option<Vec<Option<Inner>>>`；只剥一层 Option 与一层 Vec（顺序无关）。
pub(crate) fn sequence_user_ty_(ty: &Type) -> Type {
    let mut current = ty.clone();
    for _ in 0usize..2usize {
        let Type::Path(path) = &current else {
            break;
        };
        let Some(segment) = path.path.segments.last() else {
            break;
        };
        if segment.ident != "Option" && segment.ident != "Vec" {
            break;
        }
        let PathArguments::AngleBracketed(args) = &segment.arguments else {
            break;
        };
        let Some(GenericArgument::Type(inner)) = args.args.first() else {
            break;
        };
        current = inner.clone();
    }
    current
}

/// 解析 owned 切片容器的类型参数：返回 `(元素类型, allocator 类型)`。
///
/// `allocator` 在 `Box<[T]>` 这类省略 allocator 实参时返回 `None`（生成物用
/// `Global`）。仅对 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>` 返回 `Some`。
pub(crate) fn owned_slice_parts_(ty: &Type) -> Option<(Type, Option<Type>)> {
    let Type::Path(path) = ty else {
        return None;
    };
    let segment = path.path.segments.last()?;
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    let mut types = args.args.iter().filter_map(|arg| match arg {
        GenericArgument::Type(ty) => Some(ty),
        _ => None,
    });
    let first = types.next()?;
    let Type::Slice(slice) = first else {
        return None;
    };
    let allocator = types.next().cloned();
    Some(((*slice.elem).clone(), allocator))
}
