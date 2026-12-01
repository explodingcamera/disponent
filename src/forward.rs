use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use syn::{Result, spanned::Spanned};

use crate::{
    InherentConfig, Variant, cfg_attr, cfg_condition,
    conditional::{Bound, with_cfg_bounds},
};

struct ForwardCtx<'a> {
    inherent_vis: Option<&'a syn::Visibility>,
    inline: bool,
    trait_path: &'a syn::Path,
    trait_ty_generics: &'a syn::TypeGenerics<'a>,
    variants: &'a [Variant<'a>],
    inherent_trait_generics: Option<&'a syn::Generics>,
    variant_bounds: &'a TokenStream,
}

const MISSING_FALLBACK: &str =
    "Mark one enabled enum variant with `#[fallback]` to forward this method without a receiver";

/// Generate the dispatch implementation for the enum.
pub(super) fn forward_to_variant(
    inherent: Option<&InherentConfig>,
    inline: bool,
    enum_def: &syn::ItemEnum,
    trait_def: &syn::ItemTrait,
    remote_path: Option<&syn::Path>,
    variants: &[Variant<'_>],
) -> Result<TokenStream> {
    if !enum_def.generics.params.is_empty() && !trait_def.generics.params.is_empty() {
        return Err(syn::Error::new(
            enum_def.generics.span(),
            "Cannot combine enum and trait generics",
        ));
    }

    for item in &trait_def.items {
        if let Some(msg) = match item {
            syn::TraitItem::Type(_) => Some("Associated types not supported"),
            syn::TraitItem::Const(_) => Some("Associated constants not supported"),
            _ => None,
        } {
            return Err(syn::Error::new(item.span(), msg));
        }
    }

    let fallbacks: Vec<_> = variants.iter().filter(|variant| variant.fallback).collect();
    let missing_condition = (!fallbacks.is_empty()
        && fallbacks.iter().all(|variant| variant.cfg.is_some()))
    .then(|| {
        let conditions = fallbacks.iter().filter_map(|variant| variant.cfg.as_ref());
        quote!(not(any(#(#conditions),*)))
    });

    let (enum_impl_generics, enum_ty_generics, enum_where_clause) =
        enum_def.generics.split_for_impl();
    let (trait_impl_generics, trait_ty_generics, trait_where_clause) =
        trait_def.generics.split_for_impl();
    let enum_ident = &enum_def.ident;
    let local_trait_path: syn::Path = trait_def.ident.clone().into();
    let trait_path = remote_path.unwrap_or(&local_trait_path);

    let generic_trait = !trait_def.generics.params.is_empty();
    let bounds: Vec<_> = if generic_trait {
        variants
            .iter()
            .map(|variant| {
                let ty = variant.ty;
                Bound {
                    predicate: quote!(#ty: #trait_path #trait_ty_generics),
                    cfg: variant.cfg.clone(),
                }
            })
            .collect()
    } else {
        Default::default()
    };

    let inherent_vis = inherent.map(|i| match i {
        InherentConfig::Inherit => &enum_def.vis,
        InherentConfig::Explicit(vis) => vis,
    });

    with_cfg_bounds(&bounds, |variant_bounds| {
        let ctx = ForwardCtx {
            inherent_vis,
            inline,
            trait_path,
            trait_ty_generics: &trait_ty_generics,
            variants,
            inherent_trait_generics: (inherent.is_some() && generic_trait)
                .then_some(&trait_def.generics),
            variant_bounds,
        };
        let mut methods = TokenStream::new();
        for item in &trait_def.items {
            let syn::TraitItem::Fn(method) = item else {
                continue;
            };
            let method_condition = cfg_condition(&method.attrs);
            let mut emit = |fallback, condition: Option<&TokenStream>| -> Result<()> {
                let choice_cfg = cfg_attr(condition);
                let tokens = match generate_method(method, &ctx, fallback) {
                    Ok(tokens) => tokens,
                    Err(error) if method_condition.is_some() || condition.is_some() => {
                        let method_cfg = cfg_attr(method_condition.as_ref());
                        let error = error.to_compile_error();
                        quote!(#method_cfg #error)
                    }
                    Err(error) => return Err(error),
                };
                methods.extend(quote!(#choice_cfg #tokens));
                Ok(())
            };
            if method.sig.receiver().is_some() || fallbacks.is_empty() {
                emit(None, None)?;
            } else {
                // If two fallback variants are enabled, Rust reports duplicate methods.
                for fallback in &fallbacks {
                    emit(Some(*fallback), fallback.cfg.as_ref())?;
                }
                if let Some(condition) = &missing_condition {
                    emit(None, Some(condition))?;
                }
            }
        }

        if inherent.is_some() {
            Ok(quote! {
                impl #enum_impl_generics #enum_ident #enum_ty_generics #enum_where_clause {
                    #methods
                }
            })
        } else {
            let where_clause =
                build_where_clause(enum_where_clause, trait_where_clause, variant_bounds);
            Ok(quote! {
                #[automatically_derived]
                impl #enum_impl_generics #trait_impl_generics #trait_path #trait_ty_generics for #enum_ident #enum_ty_generics #where_clause {
                    #methods
                }
            })
        }
    })
}

fn generate_method(
    method: &syn::TraitItemFn,
    ctx: &ForwardCtx<'_>,
    fallback_variant: Option<&Variant<'_>>,
) -> Result<TokenStream> {
    let ForwardCtx {
        inherent_vis: inherent,
        inline,
        trait_path,
        trait_ty_generics,
        variants,
        inherent_trait_generics,
        variant_bounds,
    } = ctx;

    let mut sig = method.sig.clone();

    let has_receiver = sig.receiver().is_some();

    // Check for unsupported self types like `self: Arc<Self>`
    if has_receiver
        && let Some(receiver) = sig.receiver()
        && let syn::ReceiverKind::Typed(_, ty) = &receiver.kind
        && is_wrapped_self(ty)
    {
        return Err(syn::Error::new(
            ty.span(),
            "Arbitrary self types like `Arc<Self>` or `Box<Self>` are not supported. Use `self`, `&self`, or `&mut self` instead.",
        ));
    }

    let future_output = extract_future_output(&sig.output);
    if future_output.is_some()
        && let syn::ReturnType::Type(_, ty) = &mut sig.output
        && let syn::Type::ImplTrait(ty) = ty.as_mut()
    {
        // Use the macro's edition for lifetime capture in older caller editions.
        ty.impl_token.span = Span::mixed_site();
    }
    let output = future_output.as_ref().unwrap_or(&sig.output);
    let returns_self = returns_bare_self(output);

    if let Some(trait_gens) = inherent_trait_generics {
        // Check for generic name clashes
        let trait_names: std::collections::HashSet<_> = trait_gens
            .params
            .iter()
            .map(|p| generic_param_name(p).to_string())
            .collect();

        for param in &sig.generics.params {
            let ident = generic_param_name(param);
            if trait_names.contains(&ident.to_string()) {
                return Err(syn::Error::new(
                    ident.span(),
                    format!(
                        "Generic parameter `{}` conflicts with trait generic parameter. Use a different name.",
                        ident
                    ),
                ));
            }
        }

        sig.generics.params = trait_gens
            .params
            .iter()
            .chain(&sig.generics.params)
            .cloned()
            .collect();

        if let Some(trait_where) = &trait_gens.where_clause {
            sig.generics
                .make_where_clause()
                .predicates
                .extend(trait_where.predicates.clone());
        }
    }

    if !has_receiver
        && inherent.is_some()
        && let Some(fallback) = fallback_variant
        && let Some(where_clause) = &mut sig.generics.where_clause
    {
        for predicate in &mut where_clause.predicates {
            replace_self_in_predicate(predicate, fallback.ty);
        }
    }

    if has_receiver {
        let has_self_in_non_receiver_args = method
            .sig
            .inputs
            .iter()
            .filter_map(|arg| match arg {
                syn::FnArg::Typed(arg) => Some(arg.ty.as_ref()),
                _ => None,
            })
            .any(type_contains_self);

        if has_self_in_non_receiver_args {
            return Err(syn::Error::new(
                method.sig.span(),
                "Methods with a receiver cannot use `Self` in non-receiver parameters",
            ));
        }

        if return_type_contains_self(output) && !returns_self {
            return Err(syn::Error::new(
                method.sig.output.span(),
                "Methods with a receiver only support bare `-> Self` return types",
            ));
        }
    }

    let inner = format_ident!("__disponent_inner", span = Span::mixed_site());
    let args: Vec<_> = sig
        .inputs
        .iter_mut()
        .enumerate()
        .filter_map(|(index, arg)| {
            let syn::FnArg::Typed(arg) = arg else {
                return None;
            };
            let binding = format_ident!("__disponent_arg_{index}", span = Span::mixed_site());
            *arg.pat = syn::parse_quote!(#binding);
            let condition = cfg_condition(&arg.attrs);
            let cfg = cfg_attr(condition.as_ref());
            Some(quote!(#cfg #binding,))
        })
        .collect();

    let method_ident = &sig.ident;
    // Lifetimes may be late-bound, so let Rust infer them at the call site.
    let method_args: Vec<_> = method
        .sig
        .generics
        .params
        .iter()
        .filter_map(|param| match param {
            syn::GenericParam::Lifetime(_) => None,
            _ => Some(generic_param_name(param)),
        })
        .collect();
    let turbofish = (!method_args.is_empty()).then(|| quote! { ::<#(#method_args),*> });

    let call = |ty: &syn::Type, receiver: Option<&TokenStream>| {
        quote_spanned! {method_ident.span()=>
            <#ty as #trait_path #trait_ty_generics>::#method_ident #turbofish (#receiver #(#args)*)
        }
    };
    let wrap_return = |variant: &syn::Ident, value: TokenStream| {
        if returns_self {
            quote! { Self::#variant(#value) }
        } else {
            value
        }
    };

    let body = if let Some(receiver) = sig.receiver() {
        let (scrutinee, binding_mode) = match &receiver.kind {
            syn::ReceiverKind::Reference(_, _, mutability) => {
                (quote!(*self), quote!(ref #mutability))
            }
            syn::ReceiverKind::Typed(_, ty) => match ty.as_ref() {
                syn::Type::Reference(reference) => {
                    let mutability = &reference.mutability;
                    (quote!(*self), quote!(ref #mutability))
                }
                _ => (quote!(self), quote!()),
            },
            _ => (quote!(self), quote!()),
        };
        let receiver_arg = quote!(#inner,);
        if future_output.is_some() {
            // Dispatch before creating the async block so it only captures
            // the selected future, which may be Send even when self is not.
            let pending = format_ident!("__disponent_pending", span = Span::mixed_site());
            let future = format_ident!("__disponent_future", span = Span::mixed_site());
            let never = format_ident!("__disponent_never", span = Span::mixed_site());
            let mut generics = TokenStream::new();
            let mut future_variants = TokenStream::new();
            let mut arms = TokenStream::new();
            let mut await_futures = TokenStream::new();
            for (index, variant) in variants.iter().enumerate() {
                let Variant { ident, ty, cfg, .. } = variant;
                let cfg = cfg_attr(cfg.as_ref());
                let param = format_ident!("F{index}");
                let member = format_ident!("Variant{index}");
                let call = call(ty, Some(&receiver_arg));
                let value = wrap_return(ident, quote!(#future.await));
                generics.extend(quote!(#cfg #param,));
                future_variants.extend(quote!(#cfg #member(#param),));
                arms.extend(quote! {
                    #cfg Self::#ident(#binding_mode #inner) => __DisponentFuture::#member(#call),
                });
                await_futures.extend(quote!(#cfg __DisponentFuture::#member(#future) => #value,));
            }
            quote! {
                enum __DisponentFuture<#generics> {
                    #future_variants
                    #[allow(dead_code)]
                    Uninhabited(::core::convert::Infallible),
                }
                // With no enabled variants the first match cannot return.
                #[allow(unreachable_code)]
                {
                    let #pending = match #scrutinee { #arms };
                    async move {
                        match #pending {
                            #await_futures
                            __DisponentFuture::Uninhabited(#never) => match #never {},
                        }
                    }
                }
            }
        } else {
            let arms = variants.iter().map(|variant| {
                let Variant { ident, ty, cfg, .. } = variant;
                let cfg = cfg_attr(cfg.as_ref());
                let call = call(ty, Some(&receiver_arg));
                let value = if sig.asyncness.is_some() {
                    quote!(#call.await)
                } else {
                    call
                };
                let value = wrap_return(ident, value);
                quote!(#cfg Self::#ident(#binding_mode #inner) => #value,)
            });
            quote!(match #scrutinee { #(#arms)* })
        }
    } else if let Some(Variant { ident, ty, .. }) = fallback_variant {
        let call = call(ty, None);
        if future_output.is_some() && returns_self {
            let future = format_ident!("__disponent_future", span = Span::mixed_site());
            quote! {
                let #future = #call;
                async move { Self::#ident(#future.await) }
            }
        } else if sig.asyncness.is_some() {
            wrap_return(ident, quote!(#call.await))
        } else {
            wrap_return(ident, call)
        }
    } else {
        quote_spanned!(method_ident.span()=> ::core::compile_error!(#MISSING_FALLBACK))
    };

    let where_clause = sig.generics.where_clause.take();
    let extra_bounds = if inherent_trait_generics.is_some() {
        variant_bounds
    } else {
        &TokenStream::new()
    };
    let where_clause = build_where_clause(where_clause.as_ref(), None, extra_bounds);
    let attrs = method.attrs.iter().filter(|attr| {
        let path = attr.path();
        path.is_ident("cfg") || path.is_ident("cfg_attr") || path.is_ident("doc")
    });
    let inline_attr = (*inline).then(|| quote! { #[inline] });

    Ok(quote! { #(#attrs)* #inline_attr #inherent #sig #where_clause { #body } })
}

fn generic_param_name(p: &syn::GenericParam) -> &syn::Ident {
    match p {
        syn::GenericParam::Type(t) => &t.ident,
        syn::GenericParam::Lifetime(l) => &l.lifetime.ident,
        syn::GenericParam::Const(c) => &c.ident,
    }
}

fn extract_future_output(output: &syn::ReturnType) -> Option<syn::ReturnType> {
    let syn::ReturnType::Type(_, ty) = output else {
        return None;
    };

    let syn::Type::ImplTrait(impl_trait) = ty.as_ref() else {
        return None;
    };

    let output_ty = impl_trait
        .bounds
        .iter()
        .filter_map(|b| match b {
            syn::TypeParamBound::Trait(t) => Some(t),
            _ => None,
        })
        .find_map(|t| t.path.segments.last().filter(|s| s.ident == "Future"))
        .and_then(|s| match &s.arguments {
            syn::PathArguments::AngleBracketed(args) => Some(args),
            _ => None,
        })
        .and_then(|args| {
            args.args.iter().find_map(|arg| match arg {
                syn::GenericArgument::AssocType(at) if at.ident == "Output" => Some(at.ty.clone()),
                _ => None,
            })
        });

    output_ty.map(|t| syn::ReturnType::Type(Default::default(), Box::new(t)))
}

fn build_where_clause(
    enum_where: Option<&syn::WhereClause>,
    trait_where: Option<&syn::WhereClause>,
    extra_bounds: &TokenStream,
) -> Option<TokenStream> {
    if enum_where.is_none() && trait_where.is_none() && extra_bounds.is_empty() {
        return None;
    }

    let predicates = enum_where
        .into_iter()
        .chain(trait_where)
        .flat_map(|clause| &clause.predicates);
    Some(quote!(where #(#predicates,)* #extra_bounds))
}

fn is_wrapped_self(ty: &syn::Type) -> bool {
    let syn::Type::Path(p) = ty else { return false };
    let (Some(segment), true) = (p.path.segments.last(), p.path.segments.len() == 1) else {
        return false;
    };
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return false;
    };
    let (Some(arg), true) = (args.args.first(), args.args.len() == 1) else {
        return false;
    };
    let syn::GenericArgument::Type(syn::Type::Path(inner)) = arg else {
        return false;
    };
    inner.path.segments.len() == 1 && inner.path.segments[0].ident == "Self"
}

fn replace_self_in_predicate(predicate: &mut syn::WherePredicate, replacement: &syn::Type) {
    use syn::visit_mut::{self, VisitMut};

    struct ReplaceSelf<'a>(&'a syn::Type);

    impl VisitMut for ReplaceSelf<'_> {
        fn visit_type_mut(&mut self, ty: &mut syn::Type) {
            if matches!(ty, syn::Type::Path(path) if path.qself.is_none() && path.path.is_ident("Self"))
            {
                *ty = self.0.clone();
            } else {
                visit_mut::visit_type_mut(self, ty);
            }
        }
    }

    ReplaceSelf(replacement).visit_where_predicate_mut(predicate);
}

fn returns_bare_self(output: &syn::ReturnType) -> bool {
    let syn::ReturnType::Type(_, ty) = output else {
        return false;
    };
    let syn::Type::Path(type_path) = ty.as_ref() else {
        return false;
    };
    type_path.qself.is_none()
        && type_path.path.segments.len() == 1
        && type_path.path.segments[0].ident == "Self"
}

fn return_type_contains_self(output: &syn::ReturnType) -> bool {
    match output {
        syn::ReturnType::Default => false,
        syn::ReturnType::Type(_, ty) => type_contains_self(ty),
    }
}

fn type_contains_self(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Path(type_path) => {
            if type_path.qself.is_none()
                && type_path.path.segments.len() == 1
                && type_path.path.segments[0].ident == "Self"
            {
                return true;
            }

            type_path.path.segments.iter().any(|segment| {
                let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
                    return false;
                };
                args.args.iter().any(|arg| match arg {
                    syn::GenericArgument::Type(t) => type_contains_self(t),
                    syn::GenericArgument::AssocType(at) => type_contains_self(&at.ty),
                    _ => false,
                })
            })
        }
        syn::Type::Reference(r) => type_contains_self(&r.elem),
        syn::Type::Tuple(t) => t.elems.iter().any(type_contains_self),
        syn::Type::Paren(p) => type_contains_self(&p.elem),
        syn::Type::Group(g) => type_contains_self(&g.elem),
        syn::Type::Array(a) => type_contains_self(&a.elem),
        syn::Type::Slice(s) => type_contains_self(&s.elem),
        syn::Type::Ptr(p) => type_contains_self(&p.elem),
        _ => false,
    }
}
