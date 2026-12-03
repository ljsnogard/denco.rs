//! denco 的用户类型层派生宏。
//!
//! `#[derive(Encode)]` / `#[derive(Decode)]` 只生成格式无关的 Encoder/Decoder
//! 对象；JSON / MessagePack 的差异全部由 `abs_denco` 的格式上下文 trait 提供。
//! 当前只支持具名字段结构体（至少一个字段、无泛型/生命周期），字段类型由格式
//! 上下文的能力决定。

use proc_macro::TokenStream;

use zyn::{
    proc_macro2::TokenStream as TokenStream2,
    quote::{format_ident, quote},
    syn::{Data, DeriveInput, Field, Fields, Ident, LitStr, Type},
};

/// 为具名字段结构体生成 `abs_denco::en::TrEncodable` 实现。
///
/// 生成的 Encoder 对象只依赖 `TrEncodeCtx`；具体格式由调用方传入的上下文决定。
#[proc_macro_derive(Encode)]
pub fn derive_encode(input: TokenStream) -> TokenStream {
    let input = TokenStream2::from(input);
    let input = match zyn::syn::parse2::<DeriveInput>(input) {
        Ok(input) => input,
        Err(err) => return err.to_compile_error().into(),
    };
    match expand_encode_(&input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// 为具名字段结构体生成 `abs_denco::de::TrDecodable` 实现。
///
/// 生成的 Decoder 对象只依赖 `TrDecodeCtx`；字段输出类型由上下文固定为字段
/// 类型，父状态机不做额外转换。
#[proc_macro_derive(Decode)]
pub fn derive_decode(input: TokenStream) -> TokenStream {
    let input = TokenStream2::from(input);
    let input = match zyn::syn::parse2::<DeriveInput>(input) {
        Ok(input) => input,
        Err(err) => return err.to_compile_error().into(),
    };
    match expand_decode_(&input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn named_fields_(input: &DeriveInput) -> zyn::syn::Result<Vec<Field>> {
    if !input.generics.params.is_empty() {
        return Err(zyn::syn::Error::new_spanned(
            &input.generics,
            "denco derive 暂不支持泛型、生命周期或 const 参数",
        ));
    }
    let data = match &input.data {
        Data::Struct(data) => data,
        _ => {
            return Err(zyn::syn::Error::new_spanned(
                &input.ident,
                "denco derive 目前只支持具名字段结构体",
            ));
        }
    };
    match &data.fields {
        Fields::Named(named) if !named.named.is_empty() => {
            Ok(named.named.iter().cloned().collect())
        }
        Fields::Named(_) => Err(zyn::syn::Error::new_spanned(
            &input.ident,
            "denco derive 暂不支持空结构体",
        )),
        _ => Err(zyn::syn::Error::new_spanned(
            &input.ident,
            "denco derive 目前只支持具名字段结构体",
        )),
    }
}

struct FieldInfo {
    ident: Ident,
    ty: Type,
    name: LitStr,
}

fn field_infos_(input: &DeriveInput) -> zyn::syn::Result<Vec<FieldInfo>> {
    let fields = named_fields_(input)?;
    Ok(fields
        .into_iter()
        .map(|field| {
            let ident = field.ident.expect("具名字段必有 ident");
            let name_text = ident.to_string();
            let name = LitStr::new(
                name_text.trim_start_matches("r#"),
                zyn::proc_macro2::Span::call_site(),
            );
            FieldInfo {
                ident,
                ty: field.ty,
                name,
            }
        })
        .collect())
}

fn count_lit_(count: usize) -> zyn::proc_macro2::Literal {
    zyn::proc_macro2::Literal::usize_unsuffixed(count)
}

fn expand_encode_(input: &DeriveInput) -> zyn::syn::Result<TokenStream2> {
    let fields = field_infos_(input)?;
    let count = fields.len();
    let count_lit = count_lit_(count);
    let name = &input.ident;
    let encoder = format_ident!("__DencoEncode{}", name);
    let machine = format_ident!("__DencoEncode{}Machine", name);
    let stage = format_ident!("__DencoEncode{}Stage", name);
    let slots: Vec<Ident> = (0..count)
        .map(|index| format_ident!("__field_{}_", index))
        .collect();

    let slot_defs: Vec<TokenStream2> = fields
        .iter()
        .zip(slots.iter())
        .map(|(field, slot)| {
            let ty = &field.ty;
            quote! {
                #slot: ::core::option::Option<
                    <C as ::abs_denco::en::TrEncodeValue<#ty, C::Error>>::Encoder<'v>
                >,
            }
        })
        .collect();
    let slot_inits: Vec<TokenStream2> = slots
        .iter()
        .map(|slot| quote! { #slot: ::core::option::Option::None, })
        .collect();

    let name_arms: Vec<TokenStream2> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let literal = count_lit_(index);
            let field_name = &field.name;
            quote! { #literal => #field_name, }
        })
        .collect();

    let value_arms: Vec<TokenStream2> = fields
        .iter()
        .zip(slots.iter())
        .enumerate()
        .map(|(index, (field, slot))| {
            let literal = count_lit_(index);
            let next = count_lit_(index + 1);
            let field_ident = &field.ident;
            let ty = &field.ty;
            quote! {
                #literal => {
                    if encoder.#slot.is_none() {
                        encoder.#slot = ::core::option::Option::Some(
                            <C as ::abs_denco::en::TrEncodeValue<#ty, C::Error>>::encode(
                                &encoder.ctx_,
                                &value.#field_ident,
                            ),
                        );
                    }
                    let outcome = {
                        let mut child = encoder.#slot
                            .as_mut()
                            .expect("denco: 子编码器必须已创建");
                        child.machine().feed(&mut tx[written..])
                    };
                    match outcome {
                        ::core::result::Result::Ok(
                            ::abs_denco::en::EncodeMachineStatus::Progress { written: w, .. },
                        ) => {
                            written += w;
                            break;
                        }
                        ::core::result::Result::Ok(
                            ::abs_denco::en::EncodeMachineStatus::Success { written: w, .. },
                        ) => {
                            written += w;
                            encoder.#slot = ::core::option::Option::None;
                            encoder.stage_ = if #next == #count_lit {
                                #stage::End
                            } else {
                                #stage::Head(#next)
                            };
                        }
                        ::core::result::Result::Err(err) => {
                            return ::core::result::Result::Err(
                                encoder.ctx_.rebase_encode(err, written, total_base + written)
                            );
                        }
                    }
                }
            }
        })
        .collect();

    Ok(quote! {
            #[doc(hidden)]
            #[allow(missing_docs)]
            pub struct #encoder<'v, C: ::abs_denco::en::TrEncodeCtx> {
                value_: &'v #name,
                ctx_: C,
                stage_: #stage,
                #(#slot_defs)*
                begin_: ::core::option::Option<C::BeginStruct>,
                head_: ::core::option::Option<C::FieldHead>,
                end_: ::core::option::Option<C::EndStruct>,
                total_: usize,
            }

            #[derive(Clone, Copy, Debug, PartialEq, Eq)]
            enum #stage {
                Begin,
                Head(usize),
                Value(usize),
                End,
                Done,
            }

            #[doc(hidden)]
            #[allow(missing_docs)]
            pub struct #machine<'a, 'v, C: ::abs_denco::en::TrEncodeCtx> {
                encoder_: &'a mut #encoder<'v, C>,
            }

            #[automatically_derived]
            impl<'v, C: ::abs_denco::en::TrEncodeCtx> ::abs_denco::en::TrEncoder<#name>
                for #encoder<'v, C>
            {
                type Error = C::Error;
                type Machine<'a>
                    = #machine<'a, 'v, C>
                where
                    Self: 'a;

                fn machine(&mut self) -> Self::Machine<'_> {
                    #machine { encoder_: self }
                }
            }

            #[automatically_derived]
            impl<'v, C: ::abs_denco::en::TrEncodeCtx> ::abs_denco::en::TrEncodeMachine
                for #machine<'_, 'v, C>
            {
                type Error = C::Error;

                fn feed(
                    &mut self,
                    tx: &mut [u8],
                ) -> ::core::result::Result<
                    ::abs_denco::en::EncodeMachineStatus,
                    Self::Error,
                > {
                    use ::abs_denco::en::{
                        EncodeMachineStatus, TrEncodeCtx as _, TrEncodeMachine as _,
                        TrEncoder as _,
                    };

                    let encoder = &mut *self.encoder_;
                    let value = encoder.value_;
                    let total_base = encoder.total_;
                    let mut written = 0usize;
                    loop {
                        match encoder.stage_ {
                            #stage::Begin => {
                                if encoder.begin_.is_none() {
                                    encoder.begin_ = ::core::option::Option::Some(
                                        encoder.ctx_.begin_struct(#count_lit),
                                    );
                                }
                                let outcome = {
                                    let mut token = encoder.begin_
                                        .as_mut()
                                        .expect("denco: 结构体头必须已创建");
    token.feed(&mut tx[written..])
                                };
                                match outcome {
                                    ::core::result::Result::Ok(
                                        EncodeMachineStatus::Progress { written: w, .. },
                                    ) => {
                                        written += w;
                                        break;
                                    }
                                    ::core::result::Result::Ok(
                                        EncodeMachineStatus::Success { written: w, .. },
                                    ) => {
                                        written += w;
                                        encoder.begin_ = ::core::option::Option::None;
                                        encoder.stage_ = #stage::Head(0usize);
                                    }
                                    ::core::result::Result::Err(err) => {
                                        return ::core::result::Result::Err(
                                            encoder.ctx_.rebase_encode(
                                                err,
                                                written,
                                                total_base + written,
                                            ),
                                        );
                                    }
                                }
                            }
                            #stage::Head(index) => {
                                let field_name = match index {
                                    #(#name_arms)*
                                    _ => ::core::unreachable!(),
                                };
                                if encoder.head_.is_none() {
                                    encoder.head_ = ::core::option::Option::Some(
                                        encoder.ctx_.field_head(index, field_name),
                                    );
                                }
                                let outcome = {
                                    let mut token = encoder.head_
                                        .as_mut()
                                        .expect("denco: 字段头必须已创建");
                                    token.feed(&mut tx[written..])
                                };
                                match outcome {
                                    ::core::result::Result::Ok(
                                        EncodeMachineStatus::Progress { written: w, .. },
                                    ) => {
                                        written += w;
                                        break;
                                    }
                                    ::core::result::Result::Ok(
                                        EncodeMachineStatus::Success { written: w, .. },
                                    ) => {
                                        written += w;
                                        encoder.head_ = ::core::option::Option::None;
                                        encoder.stage_ = #stage::Value(index);
                                    }
                                    ::core::result::Result::Err(err) => {
                                        return ::core::result::Result::Err(
                                            encoder.ctx_.rebase_encode(
                                                err,
                                                written,
                                                total_base + written,
                                            ),
                                        );
                                    }
                                }
                            }
                            #stage::Value(index) => {
                                match index {
                                    #(#value_arms)*
                                    _ => ::core::unreachable!(),
                                }
                            }
                            #stage::End => {
                                if encoder.end_.is_none() {
                                    encoder.end_ = ::core::option::Option::Some(
                                        encoder.ctx_.end_struct(),
                                    );
                                }
                                let outcome = {
                                    let mut token = encoder.end_
                                        .as_mut()
                                        .expect("denco: 结构体尾必须已创建");
                                    token.feed(&mut tx[written..])
                                };
                                match outcome {
                                    ::core::result::Result::Ok(
                                        EncodeMachineStatus::Progress { written: w, .. },
                                    ) => {
                                        written += w;
                                        break;
                                    }
                                    ::core::result::Result::Ok(
                                        EncodeMachineStatus::Success { written: w, .. },
                                    ) => {
                                        written += w;
                                        encoder.end_ = ::core::option::Option::None;
                                        encoder.stage_ = #stage::Done;
                                    }
                                    ::core::result::Result::Err(err) => {
                                        return ::core::result::Result::Err(
                                            encoder.ctx_.rebase_encode(
                                                err,
                                                written,
                                                total_base + written,
                                            ),
                                        );
                                    }
                                }
                            }
                            #stage::Done => {
                                encoder.total_ += written;
                                return ::core::result::Result::Ok(
                                    EncodeMachineStatus::Success {
                                        written,
                                        sum: encoder.total_,
                                    },
                                );
                            }
                        }
                    }
                    encoder.total_ += written;
                    let needed = match encoder.stage_ {
                        #stage::Begin | #stage::Head(_) | #stage::End => 1usize,
                        #stage::Value(_) | #stage::Done => 0usize,
                    };
                    ::core::result::Result::Ok(EncodeMachineStatus::Progress { written, needed })
                }
            }

            #[automatically_derived]
            impl ::abs_denco::en::TrEncodable for #name {
                type Encoder<'v, C: ::abs_denco::en::TrEncodeCtx>
                    = #encoder<'v, C>
                where
                    Self: 'v;

                fn encode<'v, C: ::abs_denco::en::TrEncodeCtx>(
                    value: &'v Self,
                    ctx: C,
                ) -> Self::Encoder<'v, C> {
                    #encoder {
                        value_: value,
                        ctx_: ctx,
                        stage_: #stage::Begin,
                        #(#slot_inits)*
                        begin_: ::core::option::Option::None,
                        head_: ::core::option::Option::None,
                        end_: ::core::option::Option::None,
                        total_: 0usize,
                    }
                }
            }
        })
}

fn expand_decode_(input: &DeriveInput) -> zyn::syn::Result<TokenStream2> {
    let fields = field_infos_(input)?;
    let count = fields.len();
    let count_lit = count_lit_(count);
    let name = &input.ident;
    let decoder = format_ident!("__DencoDecode{}", name);
    let machine = format_ident!("__DencoDecode{}Machine", name);
    let stage = format_ident!("__DencoDecode{}Stage", name);
    let decoder_slots: Vec<Ident> = (0..count)
        .map(|index| format_ident!("__decoder_{}_", index))
        .collect();
    let value_slots: Vec<Ident> = (0..count)
        .map(|index| format_ident!("__value_{}_", index))
        .collect();

    let decoder_defs: Vec<TokenStream2> = fields
        .iter()
        .zip(decoder_slots.iter())
        .map(|(field, slot)| {
            let ty = &field.ty;
            quote! {
                #slot: ::core::option::Option<
                    <C as ::abs_denco::de::TrDecodeValue<#ty, C::Error>>::Decoder
                >,
            }
        })
        .collect();
    let value_defs: Vec<TokenStream2> = fields
        .iter()
        .zip(value_slots.iter())
        .map(|(field, slot)| {
            let ty = &field.ty;
            quote! { #slot: ::core::option::Option<#ty>, }
        })
        .collect();
    let decoder_inits: Vec<TokenStream2> = decoder_slots
        .iter()
        .map(|slot| quote! { #slot: ::core::option::Option::None, })
        .collect();
    let value_inits: Vec<TokenStream2> = value_slots
        .iter()
        .map(|slot| quote! { #slot: ::core::option::Option::None, })
        .collect();

    let name_arms: Vec<TokenStream2> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let literal = count_lit_(index);
            let field_name = &field.name;
            quote! { #literal => #field_name, }
        })
        .collect();

    let value_arms: Vec<TokenStream2> = fields
        .iter()
        .zip(decoder_slots.iter())
        .zip(value_slots.iter())
        .enumerate()
        .map(|(index, ((field, decoder_slot), value_slot))| {
            let literal = count_lit_(index);
            let next = count_lit_(index + 1);
            let ty = &field.ty;
            quote! {
                #literal => {
                    if decoder.#decoder_slot.is_none() {
                        decoder.#decoder_slot = ::core::option::Option::Some(
                            <C as ::abs_denco::de::TrDecodeValue<#ty, C::Error>>::decode(
                                &decoder.ctx_,
                            ),
                        );
                    }
                    let outcome = {
                        let mut child = decoder.#decoder_slot
                            .as_mut()
                            .expect("denco: 子解码器必须已创建");
                        child.machine().feed(&rx[read..])
                    };
                    match outcome {
                        ::core::result::Result::Ok(
                            ::abs_denco::de::DecodeMachineStatus::Progress { read: r, .. },
                        ) => {
                            read += r;
                            break;
                        }
                        ::core::result::Result::Ok(
                            ::abs_denco::de::DecodeMachineStatus::Success { read: r, .. },
                        ) => {
                            read += r;
                            let child = decoder.#decoder_slot
                                .take()
                                .expect("denco: 子解码器必须存在");
                            let value = child.try_into_output().unwrap_or_else(|_| {
                                ::core::panic!("denco: 子解码器成功态必须能取走输出")
                            });
                            decoder.#value_slot = ::core::option::Option::Some(value);
                            decoder.stage_ = if #next == #count_lit {
                                #stage::End
                            } else {
                                #stage::Head(#next)
                            };
                        }
                        ::core::result::Result::Err(err) => {
                            return ::core::result::Result::Err(
                                decoder.ctx_.rebase_decode(err, read, total_base + read)
                            );
                        }
                    }
                }
            }
        })
        .collect();

    let complete_checks: Vec<TokenStream2> = value_slots
        .iter()
        .map(|slot| quote! { complete &= self.#slot.is_some(); })
        .collect();
    let field_inits: Vec<TokenStream2> = fields
        .iter()
        .zip(value_slots.iter())
        .map(|(field, slot)| {
            let field_ident = &field.ident;
            quote! {
                #field_ident: #slot.expect("denco: 字段槽必须完整"),
            }
        })
        .collect();

    Ok(quote! {
        #[doc(hidden)]
        #[allow(missing_docs)]
        pub struct #decoder<C: ::abs_denco::de::TrDecodeCtx> {
            ctx_: C,
            stage_: #stage,
            #(#decoder_defs)*
            #(#value_defs)*
            begin_: ::core::option::Option<C::BeginStruct>,
            head_: ::core::option::Option<C::FieldHead>,
            end_: ::core::option::Option<C::EndStruct>,
            total_: usize,
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum #stage {
            Begin,
            Head(usize),
            Value(usize),
            End,
            Done,
        }

        #[doc(hidden)]
        #[allow(missing_docs)]
        pub struct #machine<'a, C: ::abs_denco::de::TrDecodeCtx> {
            decoder_: &'a mut #decoder<C>,
        }

        #[automatically_derived]
        impl<C: ::abs_denco::de::TrDecodeCtx> ::abs_denco::de::TrDecoder<#name>
            for #decoder<C>
        {
            type Error = C::Error;
            type Machine<'a>
                = #machine<'a, C>
            where
                Self: 'a;
            type Output = #name;

            fn machine(&mut self) -> Self::Machine<'_> {
                #machine { decoder_: self }
            }

            fn try_into_output(self) -> ::core::result::Result<Self::Output, Self> {
                let mut complete = self.stage_ == #stage::Done;
                #(#complete_checks)*
                if !complete {
                    return ::core::result::Result::Err(self);
                }
                let #decoder { #(#value_slots),*, .. } = self;
                ::core::result::Result::Ok(#name {
                    #(#field_inits)*
                })
            }
        }

        #[automatically_derived]
        impl<C: ::abs_denco::de::TrDecodeCtx> ::abs_denco::de::TrDecodeMachine
            for #machine<'_, C>
        {
            type Error = C::Error;

            fn feed(
                &mut self,
                rx: &[u8],
            ) -> ::core::result::Result<
                ::abs_denco::de::DecodeMachineStatus,
                Self::Error,
            > {
                use ::abs_denco::de::{
                    DecodeMachineStatus, TrDecodeCtx as _, TrDecodeMachine as _,
                    TrDecoder as _,
                };

                let decoder = &mut *self.decoder_;
                let total_base = decoder.total_;
                let mut read = 0usize;
                loop {
                    match decoder.stage_ {
                        #stage::Begin => {
                            if decoder.begin_.is_none() {
                                decoder.begin_ = ::core::option::Option::Some(
                                    decoder.ctx_.begin_struct(#count_lit),
                                );
                            }
                            let outcome = {
                                let mut token = decoder.begin_
                                    .as_mut()
                                    .expect("denco: 结构体头必须已创建");
                                token.feed(&rx[read..])
                            };
                            match outcome {
                                ::core::result::Result::Ok(
                                    DecodeMachineStatus::Progress { read: r, .. },
                                ) => {
                                    read += r;
                                    break;
                                }
                                ::core::result::Result::Ok(
                                    DecodeMachineStatus::Success { read: r, .. },
                                ) => {
                                    read += r;
                                    decoder.begin_ = ::core::option::Option::None;
                                    decoder.stage_ = #stage::Head(0usize);
                                }
                                ::core::result::Result::Err(err) => {
                                    return ::core::result::Result::Err(
                                        decoder.ctx_.rebase_decode(
                                            err,
                                            read,
                                            total_base + read,
                                        ),
                                    );
                                }
                            }
                        }
                        #stage::Head(index) => {
                            let field_name = match index {
                                #(#name_arms)*
                                _ => ::core::unreachable!(),
                            };
                            if decoder.head_.is_none() {
                                decoder.head_ = ::core::option::Option::Some(
                                    decoder.ctx_.field_head(index, field_name),
                                );
                            }
                            let outcome = {
                                let mut token = decoder.head_
                                    .as_mut()
                                    .expect("denco: 字段头必须已创建");
                                token.feed(&rx[read..])
                            };
                            match outcome {
                                ::core::result::Result::Ok(
                                    DecodeMachineStatus::Progress { read: r, .. },
                                ) => {
                                    read += r;
                                    break;
                                }
                                ::core::result::Result::Ok(
                                    DecodeMachineStatus::Success { read: r, .. },
                                ) => {
                                    read += r;
                                    decoder.head_ = ::core::option::Option::None;
                                    decoder.stage_ = #stage::Value(index);
                                }
                                ::core::result::Result::Err(err) => {
                                    return ::core::result::Result::Err(
                                        decoder.ctx_.rebase_decode(
                                            err,
                                            read,
                                            total_base + read,
                                        ),
                                    );
                                }
                            }
                        }
                        #stage::Value(index) => {
                            match index {
                                #(#value_arms)*
                                _ => ::core::unreachable!(),
                            }
                        }
                        #stage::End => {
                            if decoder.end_.is_none() {
                                decoder.end_ = ::core::option::Option::Some(
                                    decoder.ctx_.end_struct(),
                                );
                            }
                            let outcome = {
                                let mut token = decoder.end_
                                    .as_mut()
                                    .expect("denco: 结构体尾必须已创建");
                                token.feed(&rx[read..])
                            };
                            match outcome {
                                ::core::result::Result::Ok(
                                    DecodeMachineStatus::Progress { read: r, .. },
                                ) => {
                                    read += r;
                                    break;
                                }
                                ::core::result::Result::Ok(
                                    DecodeMachineStatus::Success { read: r, .. },
                                ) => {
                                    read += r;
                                    decoder.end_ = ::core::option::Option::None;
                                    decoder.stage_ = #stage::Done;
                                }
                                ::core::result::Result::Err(err) => {
                                    return ::core::result::Result::Err(
                                        decoder.ctx_.rebase_decode(
                                            err,
                                            read,
                                            total_base + read,
                                        ),
                                    );
                                }
                            }
                        }
                        #stage::Done => {
                            decoder.total_ += read;
                            return ::core::result::Result::Ok(
                                DecodeMachineStatus::Success {
                                    read,
                                    sum: decoder.total_,
                                },
                            );
                        }
                    }
                }
                decoder.total_ += read;
                let needed = match decoder.stage_ {
                    #stage::Begin | #stage::Head(_) | #stage::End => 1usize,
                    #stage::Value(_) | #stage::Done => 0usize,
                };
                ::core::result::Result::Ok(DecodeMachineStatus::Progress { read, needed })
            }
        }

        #[automatically_derived]
        impl ::abs_denco::de::TrDecodable for #name {
            type Decoder<C: ::abs_denco::de::TrDecodeCtx> = #decoder<C>;

            fn decode<C: ::abs_denco::de::TrDecodeCtx>(ctx: C) -> Self::Decoder<C> {
                #decoder {
                    ctx_: ctx,
                    stage_: #stage::Begin,
                    #(#decoder_inits)*
                    #(#value_inits)*
                    begin_: ::core::option::Option::None,
                    head_: ::core::option::Option::None,
                    end_: ::core::option::Option::None,
                    total_: 0usize,
                }
            }
        }
    })
}
