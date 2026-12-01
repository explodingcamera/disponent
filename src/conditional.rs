use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::Result;

/// A where predicate that is present only under its cfg condition.
pub(super) struct Bound {
    pub predicate: TokenStream,
    pub cfg: Option<TokenStream>,
}

/// Collect the conditions that control whether an item exists.
pub(super) fn cfg_condition(attrs: &[syn::Attribute]) -> Option<TokenStream> {
    let conditions: Vec<_> = attrs
        .iter()
        .filter_map(|attr| cfg_meta(&attr.meta))
        .collect();
    (!conditions.is_empty()).then(|| quote!(all(#(#conditions),*)))
}

fn cfg_meta(meta: &syn::Meta) -> Option<TokenStream> {
    let syn::Meta::List(list) = meta else {
        return None;
    };
    if list.path.is_ident("cfg") {
        let args = list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .ok()?;
        let condition = args.first()?;
        return Some(quote!(#condition));
    }
    if list.path.is_ident("cfg_attr") {
        let args = list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .ok()?;
        let mut args = args.iter();
        let predicate = args.next()?;
        let conditions: Vec<_> = args.filter_map(cfg_meta).collect();
        return (!conditions.is_empty())
            .then(|| quote!(any(not(#predicate), all(#(#conditions),*))));
    }
    None
}

/// Emit a cfg attribute when there is a condition to apply.
pub(super) fn cfg_attr(condition: Option<&TokenStream>) -> Option<TokenStream> {
    condition.map(|condition| quote!(#[cfg(#condition)]))
}

/// Generate an item with only the where predicates enabled in the caller.
pub(super) fn with_cfg_bounds(
    bounds: &[Bound],
    generate: impl FnOnce(&TokenStream) -> Result<TokenStream>,
) -> Result<TokenStream> {
    let mut unconditional = TokenStream::new();
    let mut conditional = Vec::new();
    for bound in bounds {
        let predicate = &bound.predicate;
        if let Some(condition) = &bound.cfg {
            conditional.push((condition, predicate));
        } else {
            unconditional.extend(quote!(#predicate,));
        }
    }
    if conditional.is_empty() {
        return generate(&unconditional);
    }

    // Rust does not support attributes on where predicates. Assemble the
    // predicates after cfg expansion, without duplicating the implementation.
    let mut macros = TokenStream::new();
    for (index, (condition, predicate)) in conditional.iter().enumerate() {
        let current = format_ident!("__disponent_bounds_{index}");
        let next = format_ident!("__disponent_bounds_{}", index + 1);
        macros.extend(quote! {
            #[cfg(#condition)]
            macro_rules! #current {
                ($($bounds:tt)*) => { #next!($($bounds)* #predicate,); };
            }
            #[cfg(not(#condition))]
            macro_rules! #current {
                ($($bounds:tt)*) => { #next!($($bounds)*); };
            }
        });
    }
    let last = format_ident!("__disponent_bounds_{}", conditional.len());
    let item = generate(&quote!(#unconditional $($bounds)*))?;
    Ok(quote! {
        const _: () = {
            #macros
            macro_rules! #last {
                ($($bounds:tt)*) => { #item };
            }
            __disponent_bounds_0!();
        };
    })
}
