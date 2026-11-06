//! `#[derive(FlagSet)]` for [`vercel-flags`](https://docs.rs/vercel-flags).
//!
//! <div class="warning">
//!
//! **Experimental alpha.** This SDK is in early development and is published
//! only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
//! alpha, may change the API or behaviour incompatibly, and it is not yet
//! recommended for production use. Cargo can update between alpha releases, so
//! pin an exact version (`=0.1.0-alpha.N`) and read the
//! [release notes](https://github.com/vercel/vercel-rs/releases) before
//! upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).
//!
//! </div>
//!
//! Use it through `vercel-flags` with the `derive` feature; the generated
//! code only calls `vercel-flags`' public API.

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{Data, DeriveInput, Expr, Fields, Ident, LitStr, Token, Type, parse_macro_input};

/// Implements `vercel_flags::FlagSet` and `Default` for a struct of flags.
///
/// Fields reference a declared flag, `#[flag(SUMMER_SALE)]` (any expression:
/// a `const`, a function call or a `LazyLock`), or declare one
/// inline: `#[flag(default = 10, key = "max-items", description = "…",
/// options = &[…], decide = path::to::fn)]` (the key defaults to the field
/// name in kebab-case; `decide` makes a local flag). `#[flag_set(source =
/// Marketing)]` sets the source; the default is `DefaultSource`.
#[proc_macro_derive(FlagSet, attributes(flag, flag_set))]
pub fn derive_flag_set(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

enum FieldFlag {
    /// `#[flag(EXPR)]`: a declared flag (a `const`, a call or a `LazyLock`).
    Declared(Expr),
    /// `#[flag(default = …, …)]`.
    Inline(Box<Inline>),
}

struct Inline {
    key: Option<LitStr>,
    default: Expr,
    description: Option<LitStr>,
    options: Option<Expr>,
    decide: Option<Expr>,
}

impl Parse for FieldFlag {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        if input.peek2(Token![=]) {
            let mut key = None;
            let mut default = None;
            let mut description = None;
            let mut options = None;
            let mut decide = None;
            let pairs = Punctuated::<KeyValue, Token![,]>::parse_terminated(input)?;
            for pair in pairs {
                match pair.name.to_string().as_str() {
                    "key" => key = Some(lit_str(pair.value)?),
                    "default" => default = Some(pair.value),
                    "description" => description = Some(lit_str(pair.value)?),
                    "options" => options = Some(pair.value),
                    "decide" => decide = Some(pair.value),
                    other => {
                        return Err(syn::Error::new(
                            pair.name.span(),
                            format!(
                                "unknown `flag` option `{other}`; expected key, default, description, options or decide"
                            ),
                        ));
                    }
                }
            }
            let default = default.ok_or_else(|| {
                syn::Error::new(Span::call_site(), "inline flags need `default = …`")
            })?;
            Ok(Self::Inline(Box::new(Inline {
                key,
                default,
                description,
                options,
                decide,
            })))
        } else {
            Ok(Self::Declared(input.parse()?))
        }
    }
}

struct KeyValue {
    name: Ident,
    value: Expr,
}

impl Parse for KeyValue {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let name = input.parse()?;
        input.parse::<Token![=]>()?;
        Ok(Self {
            name,
            value: input.parse()?,
        })
    }
}

fn lit_str(expr: Expr) -> syn::Result<LitStr> {
    match expr {
        Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(lit),
            ..
        }) => Ok(lit),
        other => Err(syn::Error::new_spanned(other, "expected a string literal")),
    }
}

struct SetOptions {
    source: Option<Type>,
}

impl Parse for SetOptions {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let name: Ident = input.parse()?;
        if name != "source" {
            return Err(syn::Error::new(name.span(), "expected `source = Type`"));
        }
        input.parse::<Token![=]>()?;
        Ok(Self {
            source: Some(input.parse()?),
        })
    }
}

// @lat: [[flags#Crates#Flags SDK#Declaring Flags#Derived Flag Sets]]
fn expand(input: DeriveInput) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`FlagSet` can only be derived for structs",
        ));
    };
    let Fields::Named(fields) = &data.fields else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`FlagSet` needs named fields",
        ));
    };
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "`FlagSet` structs cannot be generic",
        ));
    }
    let mut source: Type = syn::parse_quote!(::vercel_flags::DefaultSource);
    for attr in &input.attrs {
        if attr.path().is_ident("flag_set")
            && let Some(ty) = attr.parse_args::<SetOptions>()?.source
        {
            source = ty;
        }
    }

    let mut reads = Vec::new();
    let mut definitions = Vec::new();
    let mut values = Vec::new();
    let mut defaults = Vec::new();
    for field in &fields.named {
        let Some(ident) = &field.ident else { continue };
        let ty = &field.ty;
        let attr = field
            .attrs
            .iter()
            .find(|attr| attr.path().is_ident("flag"))
            .ok_or_else(|| syn::Error::new_spanned(ident, "every field needs `#[flag(...)]`"))?;
        let flag = match attr.parse_args::<FieldFlag>()? {
            FieldFlag::Declared(expr) => quote!(::vercel_flags::__private::flag::<#ty, _>(&#expr)),
            FieldFlag::Inline(inline) => {
                let Inline {
                    key,
                    default,
                    description,
                    options,
                    decide,
                } = *inline;
                let key = key.unwrap_or_else(|| {
                    // `r#type` is the flag `type`.
                    LitStr::new(&ident.unraw().to_string().replace('_', "-"), ident.span())
                });
                let description = description.map(|d| quote!(.description(#d)));
                let options = options.map(|o| quote!(.options(#o)));
                let body = match decide {
                    Some(decide) => quote! {
                        ::vercel_flags::Flag::<#ty, ::vercel_flags::Local<_>>::builder(#key)
                            #description #options .decide(#decide).default_value(#default)
                    },
                    None => quote! {
                        ::vercel_flags::Flag::<#ty, #source>::builder(#key)
                            #description #options .default_value(#default)
                    },
                };
                quote!(::vercel_flags::__private::flag::<#ty, _>(&(#body)))
            }
        };
        reads.push(quote!(#ident: decisions.get(#flag)));
        definitions.push(quote!(#flag.definition()));
        values.push(quote! {
            if let ::core::result::Result::Ok(value) = ::vercel_flags::__private::serde_json::to_value(&self.#ident) {
                values.push((#flag.key(), value));
            }
        });
        defaults.push(quote!(#ident: ::core::clone::Clone::clone(#flag.default_value())));
    }

    Ok(quote! {
        impl ::vercel_flags::FlagSet<#source> for #name {
            fn from_decisions(decisions: &::vercel_flags::Decisions<'_, #source>) -> Self {
                Self { #(#reads),* }
            }

            fn definitions() -> ::std::vec::Vec<::vercel_flags::FlagDefinition> {
                ::std::vec![#(#definitions),*]
            }

            fn values(&self) -> ::std::vec::Vec<(&'static str, ::vercel_flags::__private::serde_json::Value)> {
                let mut values = ::std::vec::Vec::new();
                #(#values)*
                values
            }
        }

        impl ::core::default::Default for #name {
            fn default() -> Self {
                Self { #(#defaults),* }
            }
        }
    })
}
