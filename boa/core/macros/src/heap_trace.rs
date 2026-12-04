//! Derive macro `#[derive(HeapTrace)]` for `boa_heap::Trace`.
//!
//! Rejects rooted handle types (`JsValue`, `JsObject`, `Global`, `GlobalValue`) anywhere inside
//! field types at compile time, even when annotated with `#[boa_heap(ignore)]`.

use std::collections::HashSet;

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{
    Attribute, Data, DeriveInput, Field, Fields, GenericArgument, Path, PathArguments, ReturnType,
    Type, TypeParamBound,
};

const FORBIDDEN_TYPES: &[&str] = &["JsValue", "JsObject", "Global", "GlobalValue"];

/// Entry point for `#[derive(HeapTrace)]`.
pub(crate) fn derive_heap_trace(mut input: DeriveInput) -> syn::Result<TokenStream> {
    let is_empty = parse_container_attrs(&input.attrs)?;
    let params: HashSet<String> = input
        .generics
        .type_params()
        .map(|tp| tp.ident.to_string())
        .collect();
    let (mut bounds, mut errors) = (Vec::new(), None);
    let body = match &input.data {
        Data::Struct(s) => {
            build_struct_body(&s.fields, &params, is_empty, &mut bounds, &mut errors)
        }
        Data::Enum(e) => build_enum_body(e, &params, is_empty, &mut bounds, &mut errors),
        Data::Union(u) => {
            return Err(syn::Error::new_spanned(
                u.union_token,
                "`HeapTrace` cannot be derived for unions",
            ));
        }
    };
    if let Some(err) = errors {
        return Err(err);
    }
    if !bounds.is_empty() {
        let wc = input.generics.make_where_clause();
        for ty in bounds {
            wc.predicates
                .push(syn::parse_quote!(#ty: ::boa_heap::Trace));
        }
    }
    let name = &input.ident;
    let (impl_g, ty_g, where_c) = input.generics.split_for_impl();
    if is_empty {
        return Ok(quote! {
            impl #impl_g ::boa_heap::Trace for #name #ty_g #where_c {
                #[inline]
                fn trace(&self, _visitor: &mut ::boa_heap::Visitor) {}
            }
        });
    }
    Ok(quote! {
        impl #impl_g ::boa_heap::Trace for #name #ty_g #where_c {
            #[inline]
            fn trace(&self, visitor: &mut ::boa_heap::Visitor) {
                let _ = visitor;
                #body
            }
        }
    })
}

fn build_struct_body(
    fields: &Fields,
    params: &HashSet<String>,
    is_empty: bool,
    bounds: &mut Vec<Type>,
    errors: &mut Option<syn::Error>,
) -> TokenStream {
    let stmts = fields
        .iter()
        .enumerate()
        .filter(|&(_, f)| inspect_field(f, params, is_empty, bounds, errors))
        .map(|(i, f)| {
            let acc = f.ident.as_ref().map_or_else(
                || {
                    let idx = syn::Index::from(i);
                    quote!(&self.#idx)
                },
                |id| quote!(&self.#id),
            );
            quote! { ::boa_heap::Trace::trace(#acc, visitor); }
        });
    quote! { #(#stmts)* }
}

fn build_enum_body(
    data: &syn::DataEnum,
    params: &HashSet<String>,
    is_empty: bool,
    bounds: &mut Vec<Type>,
    errors: &mut Option<syn::Error>,
) -> TokenStream {
    let mut arms = Vec::with_capacity(data.variants.len());
    for variant in &data.variants {
        if let Err(err) = reject_variant_attrs(&variant.attrs) {
            push_err(errors, err);
        }
        let v = &variant.ident;
        let (mut pats, mut calls) = (Vec::new(), Vec::new());
        for (i, f) in variant.fields.iter().enumerate() {
            let traced = inspect_field(f, params, is_empty, bounds, errors);
            let bind = f.ident.clone().unwrap_or_else(|| format_ident!("__f_{i}"));
            if traced {
                pats.push(quote! { #bind });
                calls.push(quote! { ::boa_heap::Trace::trace(#bind, visitor); });
            } else if f.ident.is_some() {
                pats.push(quote! { #bind: _ });
            } else {
                pats.push(quote! { _ });
            }
        }
        arms.push(match &variant.fields {
            Fields::Unit => quote! { Self::#v => {} },
            Fields::Named(_) => quote! { Self::#v { #(#pats),* } => { #(#calls)* } },
            Fields::Unnamed(_) => quote! { Self::#v(#(#pats),*) => { #(#calls)* } },
        });
    }
    if arms.is_empty() {
        quote! { match *self {} }
    } else {
        quote! { match self { #(#arms)* } }
    }
}

fn inspect_field(
    field: &Field,
    params: &HashSet<String>,
    is_empty: bool,
    bounds: &mut Vec<Type>,
    errors: &mut Option<syn::Error>,
) -> bool {
    let mut mentions = false;
    visit_type_paths(&field.ty, &mut |path| {
        for seg in &path.segments {
            if FORBIDDEN_TYPES.iter().any(|name| seg.ident == name) {
                let msg = format!(
                    "heap-traced types must not hold rooted handles (`{}`); \
                     use `Member<T>`, `HeapValue`, or `WeakMember<T>` instead",
                    seg.ident
                );
                push_err(errors, syn::Error::new_spanned(&seg.ident, msg));
            }
        }
        mentions |= !params.is_empty()
            && path.leading_colon.is_none()
            && path
                .segments
                .first()
                .is_some_and(|s| params.contains(&s.ident.to_string()));
    });
    let ignored = parse_ignore(&field.attrs).unwrap_or_else(|e| {
        push_err(errors, e);
        false
    });
    if !is_empty && !ignored && mentions {
        bounds.push(field.ty.clone());
    }
    !is_empty && !ignored
}

fn parse_container_attrs(attrs: &[Attribute]) -> syn::Result<bool> {
    let mut is_empty = false;
    for attr in attrs.iter().filter(|a| a.path().is_ident("boa_heap")) {
        attr.parse_nested_meta(|m| {
            if m.path.is_ident("empty") && m.input.is_empty() {
                is_empty = true;
                Ok(())
            } else {
                Err(m.error(
                    "unknown container `#[boa_heap(...)]` attribute; only `#[boa_heap(empty)]` is supported",
                ))
            }
        })?;
    }
    Ok(is_empty)
}

fn reject_variant_attrs(attrs: &[Attribute]) -> syn::Result<()> {
    let msg = "`#[boa_heap(...)]` is not supported on enum variants; \
               use `#[boa_heap(empty)]` on the container or `#[boa_heap(ignore)]` on fields";
    attrs
        .iter()
        .find(|a| a.path().is_ident("boa_heap"))
        .map_or(Ok(()), |a| Err(syn::Error::new_spanned(a, msg)))
}

fn parse_ignore(attrs: &[Attribute]) -> syn::Result<bool> {
    let mut ignored = false;
    for attr in attrs.iter().filter(|a| a.path().is_ident("boa_heap")) {
        attr.parse_nested_meta(|m| {
            if m.path.is_ident("ignore") && m.input.is_empty() {
                ignored = true;
                Ok(())
            } else {
                Err(m.error(
                    "unknown `#[boa_heap(...)]` attribute; only `#[boa_heap(ignore)]` is supported",
                ))
            }
        })?;
    }
    Ok(ignored)
}

fn visit_type_paths(ty: &Type, f: &mut impl FnMut(&Path)) {
    match ty {
        Type::Path(tp) => {
            if let Some(q) = &tp.qself {
                visit_type_paths(&q.ty, f);
            }
            visit_path(&tp.path, f);
        }
        Type::Array(t) => visit_type_paths(&t.elem, f),
        Type::Slice(t) => visit_type_paths(&t.elem, f),
        Type::Paren(t) => visit_type_paths(&t.elem, f),
        Type::Group(t) => visit_type_paths(&t.elem, f),
        Type::Reference(t) => visit_type_paths(&t.elem, f),
        Type::Ptr(t) => visit_type_paths(&t.elem, f),
        Type::Tuple(t) => t.elems.iter().for_each(|e| visit_type_paths(e, f)),
        Type::FnPtr(fp) => {
            fp.inputs.iter().for_each(|a| visit_type_paths(&a.ty, f));
            if let ReturnType::Type(_, r) = &fp.output {
                visit_type_paths(r, f);
            }
        }
        Type::TraitObject(t) => visit_bounds(&t.bounds, f),
        Type::ImplTrait(t) => visit_bounds(&t.bounds, f),
        _ => {}
    }
}

fn visit_path(path: &Path, f: &mut impl FnMut(&Path)) {
    f(path);
    for seg in &path.segments {
        match &seg.arguments {
            PathArguments::None => {}
            PathArguments::AngleBracketed(a) => {
                for arg in &a.args {
                    match arg {
                        GenericArgument::Type(t) => visit_type_paths(t, f),
                        GenericArgument::AssocType(at) => visit_type_paths(&at.ty, f),
                        GenericArgument::Constraint(c) => visit_bounds(&c.bounds, f),
                        _ => {}
                    }
                }
            }
            PathArguments::Parenthesized(a) => {
                a.inputs.iter().for_each(|x| visit_type_paths(&x.ty, f));
                if let ReturnType::Type(_, r) = &a.output {
                    visit_type_paths(r, f);
                }
            }
        }
    }
}

fn visit_bounds(
    bounds: &syn::punctuated::Punctuated<TypeParamBound, syn::Token![+]>,
    f: &mut impl FnMut(&Path),
) {
    for b in bounds {
        if let TypeParamBound::Trait(tb) = b {
            visit_path(&tb.path, f);
        }
    }
}

fn push_err(slot: &mut Option<syn::Error>, err: syn::Error) {
    match slot {
        Some(existing) => existing.combine(err),
        None => *slot = Some(err),
    }
}

#[cfg(test)]
mod tests {
    use super::derive_heap_trace;
    use quote::quote;

    #[test]
    fn empty_container_skips_trace_and_bounds() {
        let input: syn::DeriveInput = syn::parse2(quote! {
            #[boa_heap(empty)]
            struct Plain<T> {
                inner: T,
            }
        })
        .expect("parse struct");
        let tokens = derive_heap_trace(input)
            .expect("empty derive succeeds")
            .to_string();
        assert!(tokens.contains("fn trace (& self , _visitor : & mut :: boa_heap :: Visitor) { }"));
        assert!(!tokens.contains("where"));
    }

    #[test]
    fn empty_container_still_rejects_rooted_handles() {
        let input: syn::DeriveInput = syn::parse2(quote! {
            #[boa_heap(empty)]
            enum BadEnum {
                One(Option<JsValue>),
                Two { obj: GlobalValue },
            }
        })
        .expect("parse enum");
        let err = derive_heap_trace(input).expect_err("must reject rooted handles");
        let msg = err.to_string();
        assert!(msg.contains("JsValue"));
    }

    #[test]
    fn assoc_type_mentions_generates_where_bound() {
        let input: syn::DeriveInput = syn::parse2(quote! {
            struct Holder<T: SomeTrait> {
                assoc: T::Assoc,
                opt: Option<T::Assoc>,
            }
        })
        .expect("parse assoc struct");
        let tokens = derive_heap_trace(input)
            .expect("assoc derive succeeds")
            .to_string();
        assert!(tokens.contains("T :: Assoc : :: boa_heap :: Trace"));
        assert!(tokens.contains("Option < T :: Assoc > : :: boa_heap :: Trace"));
    }
}
