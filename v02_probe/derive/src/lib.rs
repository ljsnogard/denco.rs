//! denco 0.2 的 derive 探针。
//!
//! 只为验证新 trait 形状下的用户体感，不追求 v0.1 宏的完整能力。

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{
    parse_macro_input, parse_quote,
    visit_mut::VisitMut,
    Attribute, Data, DeriveInput, Field, Fields, GenericParam, Generics, Ident, Index, Lifetime,
    LitStr, Member, Type, Variant,
};

#[proc_macro_derive(Encode, attributes(denco))]
pub fn derive_encode(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_encode_(&input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

#[proc_macro_derive(Decode, attributes(denco))]
pub fn derive_decode(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_decode_(&input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

//-- ---- 属性解析 -------------------------------------------------------------

#[derive(Default)]
struct ContainerAttrs {
    rename_: Option<String>,
    transparent_: bool,
}

fn container_attrs_(attrs: &[Attribute]) -> syn::Result<ContainerAttrs> {
    let mut out = ContainerAttrs::default();
    for attr in attrs {
        if !attr.path().is_ident("denco") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                out.rename_ = Some(meta.value()?.parse::<LitStr>()?.value());
                Ok(())
            } else if meta.path.is_ident("transparent") {
                out.transparent_ = true;
                Ok(())
            } else {
                Err(meta.error("unsupported denco container attribute"))
            }
        })?;
    }
    Ok(out)
}

#[derive(Default)]
struct FieldAttrs {
    rename_: Option<String>,
    skip_: bool,
    default_: bool,
}

fn field_attrs_(attrs: &[Attribute]) -> syn::Result<FieldAttrs> {
    let mut out = FieldAttrs::default();
    for attr in attrs {
        if !attr.path().is_ident("denco") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                out.rename_ = Some(meta.value()?.parse::<LitStr>()?.value());
                Ok(())
            } else if meta.path.is_ident("skip") {
                out.skip_ = true;
                Ok(())
            } else if meta.path.is_ident("default") {
                out.default_ = true;
                Ok(())
            } else {
                Err(meta.error("unsupported denco field attribute"))
            }
        })?;
    }
    Ok(out)
}

#[derive(Default)]
struct VariantAttrs {
    rename_: Option<String>,
}

fn variant_attrs_(attrs: &[Attribute]) -> syn::Result<VariantAttrs> {
    let mut out = VariantAttrs::default();
    for attr in attrs {
        if !attr.path().is_ident("denco") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                out.rename_ = Some(meta.value()?.parse::<LitStr>()?.value());
                Ok(())
            } else {
                Err(meta.error("unsupported denco variant attribute"))
            }
        })?;
    }
    Ok(out)
}

//-- ---- 数据模型 -------------------------------------------------------------

struct FieldModel {
    member_: Member,
    ident_: Option<Ident>,
    ty_: Type,
    name_: String,
    skip_: bool,
    default_: bool,
    is_option_: bool,
}

impl FieldModel {
    fn new_(field: &Field, index: usize) -> syn::Result<Self> {
        let attrs = field_attrs_(&field.attrs)?;
        let (member, ident) = match &field.ident {
            Some(ident) => (Member::Named(ident.clone()), Some(ident.clone())),
            None => (Member::Unnamed(Index::from(index)), None),
        };
        let name = attrs.rename_.clone().unwrap_or_else(|| {
            ident
                .as_ref()
                .map(|ident| ident.to_string().trim_start_matches("r#").to_string())
                .unwrap_or_else(|| index.to_string())
        });
        let is_phantom = is_named_type_(&field.ty, "PhantomData");
        let is_option = is_named_type_(&field.ty, "Option");
        Ok(Self {
            member_: member,
            ident_: ident,
            ty_: field.ty.clone(),
            name_: name,
            skip_: attrs.skip_ || is_phantom,
            default_: attrs.default_,
            is_option_: is_option,
        })
    }
}

enum Shape {
    Unit,
    Named(Vec<FieldModel>),
    Unnamed(Vec<FieldModel>),
}

impl Shape {
    fn new_(fields: &Fields) -> syn::Result<Self> {
        match fields {
            Fields::Unit => Ok(Self::Unit),
            Fields::Named(named) => {
                let mut models = Vec::new();
                for (index, field) in named.named.iter().enumerate() {
                    models.push(FieldModel::new_(field, index)?);
                }
                Ok(Self::Named(models))
            }
            Fields::Unnamed(unnamed) => {
                let mut models = Vec::new();
                for (index, field) in unnamed.unnamed.iter().enumerate() {
                    models.push(FieldModel::new_(field, index)?);
                }
                Ok(Self::Unnamed(models))
            }
        }
    }

    fn fields_(&self) -> &[FieldModel] {
        match self {
            Self::Unit => &[],
            Self::Named(fields) | Self::Unnamed(fields) => fields,
        }
    }
}

struct VariantModel {
    ident_: Ident,
    name_: String,
    index_: u32,
    shape_: Shape,
}

impl VariantModel {
    fn new_(variant: &Variant, index: u32) -> syn::Result<Self> {
        let attrs = variant_attrs_(&variant.attrs)?;
        let name = attrs
            .rename_
            .clone()
            .unwrap_or_else(|| variant.ident.to_string().trim_start_matches("r#").to_string());
        Ok(Self {
            ident_: variant.ident.clone(),
            name_: name,
            index_: index,
            shape_: Shape::new_(&variant.fields)?,
        })
    }
}

fn is_named_type_(ty: &Type, expected: &str) -> bool {
    match ty {
        Type::Path(path) if path.qself.is_none() => path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == expected),
        _ => false,
    }
}

//-- ---- 生命周期替换 ---------------------------------------------------------

struct LifetimeReplacer<'a> {
    sources_: &'a [Ident],
    target_: Lifetime,
}

impl VisitMut for LifetimeReplacer<'_> {
    fn visit_lifetime_mut(&mut self, lifetime: &mut Lifetime) {
        if self.sources_.contains(&lifetime.ident) {
            *lifetime = self.target_.clone();
        }
    }
}

fn replaced_type_(ty: &Type, sources: &[Ident], target: &Lifetime) -> Type {
    let mut ty = ty.clone();
    LifetimeReplacer {
        sources_: sources,
        target_: target.clone(),
    }
    .visit_type_mut(&mut ty);
    ty
}

//-- ---- 通用辅助 -------------------------------------------------------------

fn add_bound_(generics: &mut Generics, predicate: syn::WherePredicate) {
    generics.make_where_clause().predicates.push(predicate);
}

fn type_name_lit_(container: &ContainerAttrs, ident: &Ident) -> String {
    container
        .rename_
        .clone()
        .unwrap_or_else(|| ident.to_string().trim_start_matches("r#").to_string())
}

fn non_skipped_(fields: &[FieldModel]) -> impl Iterator<Item = &FieldModel> {
    fields.iter().filter(|field| !field.skip_)
}

//-- ---- Encode ---------------------------------------------------------------

fn expand_encode_(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let container = container_attrs_(&input.attrs)?;
    let ident = &input.ident;
    let type_name = type_name_lit_(&container, ident);
    let mut generics = input.generics.clone();

    let body = match &input.data {
        Data::Struct(data) => encode_struct_body_(&data.fields, &container, &type_name, &mut generics)?,
        Data::Enum(data) => {
            let variants = data
                .variants
                .iter()
                .enumerate()
                .map(|(index, variant)| VariantModel::new_(variant, index as u32))
                .collect::<syn::Result<Vec<_>>>()?;
            encode_enum_body_(&variants, &type_name, &mut generics)?
        }
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                ident,
                "denco derive 不支持 union",
            ))
        }
    };

    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics ::v02_core::ser::Encode for #ident #ty_generics #where_clause {
            fn encode<'o, __DencoE: ::v02_core::ser::Encoder<'o>>(
                &self,
                encoder: &mut __DencoE,
            ) -> ::core::result::Result<(), ::v02_core::error::Error<__DencoE::Error>> {
                #body
            }
        }
    })
}

fn encode_struct_body_(
    fields: &Fields,
    container: &ContainerAttrs,
    type_name: &str,
    generics: &mut Generics,
) -> syn::Result<TokenStream2> {
    let shape = Shape::new_(fields)?;
    let all_fields = shape.fields_();

    for field in non_skipped_(all_fields) {
        let ty = &field.ty_;
        add_bound_(generics, parse_quote!(#ty: ::v02_core::ser::Encode));
    }

    if container.transparent_ {
        if all_fields.len() != 1 {
            return Err(syn::Error::new_spanned(
                quote! { #type_name },
                "#[denco(transparent)] 只能用于恰好一个字段的 newtype",
            ));
        }
        let member = &all_fields[0].member_;
        return Ok(quote! {
            ::v02_core::ser::Encode::encode(&self.#member, encoder)
        });
    }

    let body = match &shape {
        Shape::Unit => quote! {
            encoder.encode_unit_struct(#type_name)
        },
        Shape::Unnamed(fields) if fields.len() == 1 && !fields[0].skip_ => {
            let member = &fields[0].member_;
            quote! {
                encoder.encode_newtype_struct(#type_name, &self.#member)
            }
        }
        Shape::Unnamed(fields) => {
            let count = non_skipped_(fields).count();
            let encoded = non_skipped_(fields).map(|field| {
                let member = &field.member_;
                quote! {
                    state.encode_element(&self.#member)?;
                }
            });
            quote! {
                let mut state = encoder.encode_tuple_struct(#type_name, #count)?;
                #(#encoded)*
                state.finish()
            }
        }
        Shape::Named(fields) => {
            let count = non_skipped_(fields).count();
            let encoded = non_skipped_(fields).map(|field| {
                let member = &field.member_;
                let name = &field.name_;
                quote! {
                    state.encode_field(#name, &self.#member)?;
                }
            });
            quote! {
                let mut state = encoder.encode_struct(#type_name, #count)?;
                #(#encoded)*
                state.finish()
            }
        }
    };
    Ok(body)
}

fn encode_enum_body_(
    variants: &[VariantModel],
    type_name: &str,
    generics: &mut Generics,
) -> syn::Result<TokenStream2> {
    for variant in variants {
        for field in non_skipped_(variant.shape_.fields_()) {
            let ty = &field.ty_;
            add_bound_(generics, parse_quote!(#ty: ::v02_core::ser::Encode));
        }
    }

    let arms = variants.iter().map(|variant| {
        let variant_ident = &variant.ident_;
        let variant_name = &variant.name_;
        let variant_index = variant.index_;
        match &variant.shape_ {
            Shape::Unit => quote! {
                Self::#variant_ident => {
                    encoder.encode_unit_variant(#type_name, #variant_index, #variant_name)
                }
            },
            Shape::Unnamed(fields) if fields.len() == 1 && !fields[0].skip_ => quote! {
                Self::#variant_ident(__denco_v0) => {
                    encoder.encode_newtype_variant(
                        #type_name,
                        #variant_index,
                        #variant_name,
                        __denco_v0,
                    )
                }
            },
            Shape::Unnamed(fields) => {
                let patterns = fields.iter().enumerate().map(|(index, field)| {
                    if field.skip_ {
                        quote! { _ }
                    } else {
                        let binding = format_ident!("__denco_v{index}");
                        quote! { #binding }
                    }
                });
                let bindings = fields.iter().enumerate().filter_map(|(index, field)| {
                    if field.skip_ {
                        None
                    } else {
                        Some(format_ident!("__denco_v{index}"))
                    }
                });
                let count = non_skipped_(fields).count();
                quote! {
                    Self::#variant_ident(#(#patterns),*) => {
                        let mut state = encoder.encode_tuple_variant(
                            #type_name,
                            #variant_index,
                            #variant_name,
                            #count,
                        )?;
                        #(state.encode_element(#bindings)?;)*
                        state.finish()
                    }
                }
            }
            Shape::Named(fields) => {
                let bound_fields = non_skipped_(fields).collect::<Vec<_>>();
                let count = bound_fields.len();
                let has_skipped = bound_fields.len() != fields.len();
                let pattern = if has_skipped {
                    let idents = bound_fields
                        .iter()
                        .map(|field| field.ident_.as_ref().expect("具名字段必然有标识符"));
                    quote! { Self::#variant_ident { #(#idents),* , .. } }
                } else {
                    let idents = bound_fields
                        .iter()
                        .map(|field| field.ident_.as_ref().expect("具名字段必然有标识符"));
                    quote! { Self::#variant_ident { #(#idents),* } }
                };
                let encoded = bound_fields.iter().map(|field| {
                    let field_ident = field.ident_.as_ref().expect("具名字段必然有标识符");
                    let field_name = &field.name_;
                    quote! {
                        state.encode_field(#field_name, #field_ident)?;
                    }
                });
                quote! {
                    #pattern => {
                        let mut state = encoder.encode_struct_variant(
                            #type_name,
                            #variant_index,
                            #variant_name,
                            #count,
                        )?;
                        #(#encoded)*
                        state.finish()
                    }
                }
            }
        }
    });

    Ok(quote! {
        match self {
            #(#arms),*
        }
    })
}

//-- ---- Decode ---------------------------------------------------------------

fn expand_decode_(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let container = container_attrs_(&input.attrs)?;
    let ident = &input.ident;
    let type_name = type_name_lit_(&container, ident);
    let user_lifetimes = input
        .generics
        .lifetimes()
        .map(|param| param.lifetime.ident.clone())
        .collect::<Vec<_>>();
    let target: Lifetime = parse_quote!('__denco_a);

    let mut generics = input.generics.clone();
    LifetimeReplacer {
        sources_: &user_lifetimes,
        target_: target.clone(),
    }
    .visit_generics_mut(&mut generics);
    generics.params = generics
        .params
        .into_iter()
        .filter(|param| !matches!(param, GenericParam::Lifetime(_)))
        .collect();
    generics.params.insert(0, parse_quote!('__denco_a));
    generics.params.insert(1, parse_quote!(__DencoCtx));
    add_bound_(
        &mut generics,
        parse_quote!(__DencoCtx: '__denco_a),
    );

    let self_ty = self_type_(&input.generics, ident);
    let body = match &input.data {
        Data::Struct(data) => decode_struct_body_(
            &data.fields,
            &container,
            &type_name,
            &user_lifetimes,
            &target,
            &mut generics,
        )?,
        Data::Enum(data) => {
            let variants = data
                .variants
                .iter()
                .enumerate()
                .map(|(index, variant)| VariantModel::new_(variant, index as u32))
                .collect::<syn::Result<Vec<_>>>()?;
            decode_enum_body_(
                &variants,
                &type_name,
                &user_lifetimes,
                &target,
                &mut generics,
            )?
        }
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                ident,
                "denco derive 不支持 union",
            ))
        }
    };

    let (impl_generics, _, where_clause) = generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics ::v02_core::de::Decode<'__denco_a, __DencoCtx> for #self_ty #where_clause {
            fn decode<'i, __DencoD: ::v02_core::de::Decoder<'i>>(
                decoder: &mut __DencoD,
                input: &mut ::v02_core::buf::Input<'i>,
                arena: &'__denco_a __DencoCtx,
            ) -> ::core::result::Result<Self, ::v02_core::error::Error<__DencoD::Error>> {
                #body
            }
        }
    })
}

fn self_type_(generics: &Generics, ident: &Ident) -> TokenStream2 {
    let args = generics
        .params
        .iter()
        .map(|param| match param {
            GenericParam::Lifetime(_) => quote!('__denco_a),
            GenericParam::Type(param) => {
                let ident = &param.ident;
                quote!(#ident)
            }
            GenericParam::Const(param) => {
                let ident = &param.ident;
                quote!(#ident)
            }
        })
        .collect::<Vec<_>>();
    if args.is_empty() {
        quote!(#ident)
    } else {
        quote!(#ident<#(#args),*>)
    }
}

fn add_decode_field_bounds_(
    generics: &mut Generics,
    fields: &[FieldModel],
    lifetimes: &[Ident],
    target: &Lifetime,
) {
    for field in fields {
        let ty = replaced_type_(&field.ty_, lifetimes, target);
        if field.skip_ {
            add_bound_(generics, parse_quote!(#ty: ::core::default::Default));
        } else {
            add_bound_(
                generics,
                parse_quote!(#ty: ::v02_core::de::Decode<'__denco_a, __DencoCtx>),
            );
            if field.default_ || field.is_option_ {
                add_bound_(generics, parse_quote!(#ty: ::core::default::Default));
            }
        }
    }
}

fn decode_struct_body_(
    fields: &Fields,
    container: &ContainerAttrs,
    type_name: &str,
    lifetimes: &[Ident],
    target: &Lifetime,
    generics: &mut Generics,
) -> syn::Result<TokenStream2> {
    let shape = Shape::new_(fields)?;
    add_decode_field_bounds_(generics, shape.fields_(), lifetimes, target);

    if container.transparent_ {
        let all_fields = shape.fields_();
        if all_fields.len() != 1 {
            return Err(syn::Error::new_spanned(
                quote! { #type_name },
                "#[denco(transparent)] 只能用于恰好一个字段的 newtype",
            ));
        }
        let inner_ty = replaced_type_(&all_fields[0].ty_, lifetimes, target);
        return Ok(quote! {
            let __denco_inner = <#inner_ty as ::v02_core::de::Decode<'__denco_a, __DencoCtx>>::decode(
                decoder,
                input,
                arena,
            )?;
            ::core::result::Result::Ok(Self(__denco_inner))
        });
    }

    let body = match &shape {
        Shape::Unit => {
            let _ = type_name;
            quote! {
                decoder.decode_unit_struct(input, #type_name)?;
                ::core::result::Result::Ok(Self)
            }
        }
        Shape::Unnamed(fields) if fields.len() == 1 && !fields[0].skip_ => {
            quote! {
                let __denco_value = decoder.decode_newtype_struct(input, #type_name, arena)?;
                ::core::result::Result::Ok(Self(__denco_value))
            }
        }
        Shape::Unnamed(fields) => {
            let count = non_skipped_(fields).count();
            let bindings = (0..count)
                .map(|index| format_ident!("__denco_field{index}"))
                .collect::<Vec<_>>();
            let types = non_skipped_(fields)
                .map(|field| replaced_type_(&field.ty_, lifetimes, target))
                .collect::<Vec<_>>();
            let decoded = bindings.iter().zip(types.iter()).map(|(binding, ty)| {
                quote! {
                    let #binding: #ty = state
                        .next_element(arena)?
                        .ok_or_else(|| ::v02_core::error::Error::custom("tuple struct has too few elements"))?;
                }
            });
            quote! {
                let mut state = decoder.decode_seq(input)?;
                #(#decoded)*
                state.finish()?;
                ::core::result::Result::Ok(Self(#(#bindings),*))
            }
        }
        Shape::Named(fields) => {
            let decoded_fields = fields
                .iter()
                .enumerate()
                .filter(|(_, field)| !field.skip_)
                .collect::<Vec<_>>();
            let mut declarations = Vec::new();
            let mut arms = Vec::new();
            for (index, field) in &decoded_fields {
                let binding = format_ident!("__denco_field{index}");
                let ty = replaced_type_(&field.ty_, lifetimes, target);
                let name = &field.name_;
                declarations.push(quote! {
                    let mut #binding: ::core::option::Option<#ty> = ::core::option::Option::None;
                });
                arms.push(quote! {
                    #name => #binding = ::core::option::Option::Some(state.decode_field(arena)?),
                });
            }
            let constructors = fields.iter().enumerate().map(|(index, field)| {
                let member = &field.member_;
                if field.skip_ {
                    quote! {
                        #member: ::core::default::Default::default()
                    }
                } else {
                    let binding = format_ident!("__denco_field{index}");
                    let name = &field.name_;
                    if field.default_ || field.is_option_ {
                        quote! {
                            #member: #binding.unwrap_or_default()
                        }
                    } else {
                        quote! {
                            #member: #binding.ok_or_else(|| {
                                ::v02_core::error::Error::custom(::core::concat!(
                                    "missing field `",
                                    #name,
                                    "`"
                                ))
                            })?
                        }
                    }
                }
            });
            quote! {
                let mut state = decoder.decode_struct(input, #type_name)?;
                #(#declarations)*
                while let ::core::option::Option::Some(__denco_name) = state.next_field()? {
                    match __denco_name {
                        #(#arms)*
                        _ => state.skip_field()?,
                    }
                }
                state.finish()?;
                ::core::result::Result::Ok(Self {
                    #(#constructors),*
                })
            }
        }
    };
    let _ = container;
    Ok(body)
}

fn decode_enum_body_(
    variants: &[VariantModel],
    type_name: &str,
    lifetimes: &[Ident],
    target: &Lifetime,
    generics: &mut Generics,
) -> syn::Result<TokenStream2> {
    for variant in variants {
        add_decode_field_bounds_(generics, variant.shape_.fields_(), lifetimes, target);
    }

    let arms = variants.iter().map(|variant| {
        let variant_ident = &variant.ident_;
        let variant_name = &variant.name_;
        match &variant.shape_ {
            Shape::Unit => quote! {
                #variant_name => {
                    state.decode_unit()?;
                    state.finish()?;
                    ::core::result::Result::Ok(Self::#variant_ident)
                }
            },
            Shape::Unnamed(fields) if fields.len() == 1 && !fields[0].skip_ => quote! {
                #variant_name => {
                    let __denco_value = state.decode_newtype(arena)?;
                    state.finish()?;
                    ::core::result::Result::Ok(Self::#variant_ident(__denco_value))
                }
            },
            Shape::Unnamed(fields)
                if fields.iter().all(|field| !field.skip_) =>
            {
                let bindings = (0..fields.len())
                    .map(|index| format_ident!("__denco_v{index}"))
                    .collect::<Vec<_>>();
                let types = fields
                    .iter()
                    .map(|field| replaced_type_(&field.ty_, lifetimes, target))
                    .collect::<Vec<_>>();
                let decoded = bindings.iter().zip(types.iter()).map(|(binding, ty)| {
                    quote! {
                        let #binding: #ty = state.next_value(arena)?;
                    }
                });
                quote! {
                    #variant_name => {
                        #(#decoded)*
                        state.finish()?;
                        ::core::result::Result::Ok(Self::#variant_ident(#(#bindings),*))
                    }
                }
            }
            Shape::Unnamed(_) => quote! {
                #variant_name => ::core::result::Result::Err(
                    ::v02_core::error::Error::custom(
                        "tuple variants with skipped fields are not supported yet"
                    )
                )
            },
            Shape::Named(fields)
                if fields.iter().all(|field| !field.skip_) && fields.len() <= 4 =>
            {
                // 结构体变体暂时用「字段值元组」的数组形式解码；与 Encode 侧的
                // struct variant（map）不一致，因此先返回明确错误。
                let _ = fields;
                quote! {
                    #variant_name => ::core::result::Result::Err(
                        ::v02_core::error::Error::custom(
                            "struct variants are not supported yet"
                        )
                    )
                }
            }
            Shape::Named(_) => quote! {
                #variant_name => ::core::result::Result::Err(
                    ::v02_core::error::Error::custom(
                        "struct variants with skipped fields are not supported yet"
                    )
                )
            },
        }
    });

    Ok(quote! {
        let mut state = decoder.decode_enum(input, #type_name)?;
        let __denco_variant = state.variant_name()?;
        match __denco_variant {
            #(#arms),*,
            _ => ::core::result::Result::Err(
                ::v02_core::error::Error::custom("unknown enum variant")
            ),
        }
    })
}
