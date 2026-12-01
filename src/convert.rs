use proc_macro2::TokenStream;
use quote::quote;

use crate::{Variant, cfg_attr};

pub(super) fn impl_from(
    enum_def: &syn::ItemEnum,
    variants: &[Variant<'_>],
    enum_cfg: Option<&TokenStream>,
) -> TokenStream {
    let (impl_generics, ty_generics, where_clause) = enum_def.generics.split_for_impl();
    let enum_ident = &enum_def.ident;

    let impls = variants.iter().map(|variant| {
        let Variant { ident, ty, cfg, .. } = variant;
        let variant_cfg = cfg_attr(cfg.as_ref());
        quote! {
            #enum_cfg
            #variant_cfg
            #[automatically_derived]
            impl #impl_generics ::core::convert::From<#ty> for #enum_ident #ty_generics #where_clause {
                fn from(val: #ty) -> Self {
                    Self::#ident(val)
                }
            }
        }
    });

    quote! { #(#impls)* }
}

pub(super) fn impl_try_into(
    enum_def: &syn::ItemEnum,
    variants: &[Variant<'_>],
    enum_cfg: Option<&TokenStream>,
) -> TokenStream {
    let (impl_generics, ty_generics, where_clause) = enum_def.generics.split_for_impl();
    let enum_ident = &enum_def.ident;
    let enum_vis = &enum_def.vis;
    let error_ident = quote::format_ident!("{}TryIntoError", enum_ident);

    let impls = variants.iter().filter_map(|variant| {
        let Variant { ident, ty, cfg, .. } = variant;
        if is_naked_type_param(ty, enum_def) {
            return None;
        }
        let variant_cfg = cfg_attr(cfg.as_ref());
        Some(quote! {
            #enum_cfg
            #variant_cfg
            #[automatically_derived]
            impl #impl_generics ::core::convert::TryFrom<#enum_ident #ty_generics> for #ty #where_clause {
                type Error = #error_ident #ty_generics;

                fn try_from(value: #enum_ident #ty_generics) -> ::core::result::Result<#ty, Self::Error> {
                    match value {
                        #enum_ident::#ident(val) => ::core::result::Result::Ok(val),
                        other => ::core::result::Result::Err(#error_ident(other)),
                    }
                }
            }
        })
    });

    quote! {
        #enum_cfg
        #enum_vis struct #error_ident #impl_generics (#enum_vis #enum_ident #ty_generics) #where_clause;

        #enum_cfg
        impl #impl_generics ::core::fmt::Debug for #error_ident #ty_generics #where_clause {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                f.debug_struct(stringify!(#error_ident)).finish_non_exhaustive()
            }
        }

        #enum_cfg
        impl #impl_generics ::core::fmt::Display for #error_ident #ty_generics #where_clause {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                write!(f, "try_into failed")
            }
        }

        #enum_cfg
        impl #impl_generics ::core::error::Error for #error_ident #ty_generics #where_clause {}

        #(#impls)*
    }
}

fn is_naked_type_param(ty: &syn::Type, enum_def: &syn::ItemEnum) -> bool {
    let syn::Type::Path(type_path) = ty else {
        return false;
    };
    if type_path.qself.is_some() || type_path.path.segments.len() != 1 {
        return false;
    }
    let segment = &type_path.path.segments[0];
    matches!(segment.arguments, syn::PathArguments::None)
        && enum_def
            .generics
            .type_params()
            .any(|param| param.ident == segment.ident)
}
