//! Procedural macros for `rsql_driver`.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{
    Data, DeriveInput, Expr, ExprLit, Fields, FieldsNamed, FieldsUnnamed, GenericParam, Lit, Path,
    parse_macro_input,
};

/// Derive `rsql_driver::FromRow` for a struct.
///
/// # Attributes
///
/// Optional struct attribute:
/// - `#[rsql(crate = "path::to::rsql_driver")]` — override the crate path (defaults to `::rsql_driver`).
///
/// Supported field attributes under `#[rsql(...)]`:
/// - `rename = "column_name"` — look up the column by an alternate name.
/// - `column = 0` — decode by 0-based column ordinal instead of column name.
/// - `default` — use `Default::default()` when the column is absent or `NULL`.
/// - `skip` — do not read from the row; initialize with `Default::default()`.
/// - `flatten` — decode this field by calling `FromRow::from_row(row)` recursively.
///
/// Tuple structs decode fields positionally by ordinal index (`0`, `1`, ...).
#[proc_macro_derive(FromRow, attributes(rsql))]
pub fn derive_from_row(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_from_row(&input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

#[derive(Default)]
struct FieldOptions {
    rename: Option<String>,
    column: Option<usize>,
    default: bool,
    skip: bool,
    flatten: bool,
}

fn parse_crate_path(attrs: &[syn::Attribute]) -> syn::Result<TokenStream2> {
    let mut crate_path: Option<Path> = None;
    for attr in attrs {
        if !attr.path().is_ident("rsql") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("crate") {
                let expr: Expr = meta.value()?.parse()?;
                if let Expr::Lit(ExprLit {
                    lit: Lit::Str(lit_str),
                    ..
                }) = expr
                {
                    crate_path = Some(lit_str.parse()?);
                    Ok(())
                } else {
                    Err(meta.error("expected string literal for `crate`"))
                }
            } else {
                Err(meta.error("unsupported struct-level #[rsql(...)] attribute"))
            }
        })?;
    }
    Ok(crate_path.map_or_else(|| quote! { ::rsql_driver }, |path| quote! { #path }))
}

fn parse_field_options(attrs: &[syn::Attribute]) -> syn::Result<FieldOptions> {
    let mut options = FieldOptions::default();

    for attr in attrs {
        if !attr.path().is_ident("rsql") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                let expr: Expr = meta.value()?.parse()?;
                if let Expr::Lit(ExprLit {
                    lit: Lit::Str(lit_str),
                    ..
                }) = expr
                {
                    options.rename = Some(lit_str.value());
                    Ok(())
                } else {
                    Err(meta.error("expected string literal for `rename`"))
                }
            } else if meta.path.is_ident("column") {
                let expr: Expr = meta.value()?.parse()?;
                if let Expr::Lit(ExprLit {
                    lit: Lit::Int(lit_int),
                    ..
                }) = expr
                {
                    options.column = Some(lit_int.base10_parse()?);
                    Ok(())
                } else {
                    Err(meta.error("expected integer literal for `column`"))
                }
            } else if meta.path.is_ident("default") {
                options.default = true;
                Ok(())
            } else if meta.path.is_ident("skip") {
                options.skip = true;
                Ok(())
            } else if meta.path.is_ident("flatten") {
                options.flatten = true;
                Ok(())
            } else {
                Err(meta.error("unsupported #[rsql(...)] attribute"))
            }
        })?;
    }

    if options.rename.is_some() && options.column.is_some() {
        return Err(syn::Error::new_spanned(
            attrs.first(),
            "`rename` and `column` cannot be combined on the same field",
        ));
    }

    Ok(options)
}

fn expand_by_index(crate_path: &TokenStream2, idx: usize, default: bool) -> TokenStream2 {
    if default {
        quote! {
            if #idx < row.len() {
                match row.get_ref(#idx)? {
                    #crate_path::ValueRef::Null => ::core::default::Default::default(),
                    value => #crate_path::FromValueRef::from_value_ref(value)?,
                }
            } else {
                ::core::default::Default::default()
            }
        }
    } else {
        quote! {
            #crate_path::FromValueRef::from_value_ref(row.get_ref(#idx)?)?
        }
    }
}

fn expand_by_name(crate_path: &TokenStream2, col_name: &str, default: bool) -> TokenStream2 {
    if default {
        quote! {
            match row.schema().index_of(#col_name) {
                ::core::option::Option::Some(idx) => match row.get_ref(idx)? {
                    #crate_path::ValueRef::Null => ::core::default::Default::default(),
                    value => #crate_path::FromValueRef::from_value_ref(value)?,
                },
                ::core::option::Option::None => ::core::default::Default::default(),
            }
        }
    } else {
        quote! {
            {
                let idx = row.schema().index_of(#col_name).ok_or_else(|| {
                    #crate_path::Error::Decode(
                        ::std::format!("column not found: {}", #col_name),
                    )
                })?;
                #crate_path::FromValueRef::from_value_ref(row.get_ref(idx)?)?
            }
        }
    }
}

fn expand_named_fields(
    crate_path: &TokenStream2,
    fields: &FieldsNamed,
) -> syn::Result<TokenStream2> {
    let mut inits = Vec::with_capacity(fields.named.len());
    for field in &fields.named {
        let Some(field_ident) = &field.ident else {
            continue;
        };
        let opts = parse_field_options(&field.attrs)?;
        let init_expr = if opts.skip {
            quote! { ::core::default::Default::default() }
        } else if opts.flatten {
            quote! { #crate_path::FromRow::from_row(row)? }
        } else if let Some(col_idx) = opts.column {
            expand_by_index(crate_path, col_idx, opts.default)
        } else {
            let col_name = opts.rename.unwrap_or_else(|| field_ident.to_string());
            expand_by_name(crate_path, &col_name, opts.default)
        };
        inits.push(quote! { #field_ident: #init_expr });
    }
    Ok(quote! { ::core::result::Result::Ok(Self { #(#inits,)* }) })
}

fn expand_unnamed_fields(
    crate_path: &TokenStream2,
    fields: &FieldsUnnamed,
) -> syn::Result<TokenStream2> {
    let mut inits = Vec::with_capacity(fields.unnamed.len());
    for (pos, field) in fields.unnamed.iter().enumerate() {
        let opts = parse_field_options(&field.attrs)?;
        let idx = opts.column.unwrap_or(pos);
        let init_expr = if opts.skip {
            quote! { ::core::default::Default::default() }
        } else if opts.flatten {
            quote! { #crate_path::FromRow::from_row(row)? }
        } else {
            expand_by_index(crate_path, idx, opts.default)
        };
        inits.push(init_expr);
    }
    Ok(quote! { ::core::result::Result::Ok(Self(#(#inits,)*)) })
}

fn expand_from_row(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let Data::Struct(data_struct) = &input.data else {
        return Err(syn::Error::new_spanned(
            input,
            "#[derive(FromRow)] is only supported on structs",
        ));
    };

    let crate_path = parse_crate_path(&input.attrs)?;
    let ident = &input.ident;
    let generics = &input.generics;
    let (_, ty_generics, where_clause) = generics.split_for_impl();

    let lifetimes: Vec<_> = generics
        .params
        .iter()
        .filter_map(|param| match param {
            GenericParam::Lifetime(lt) => Some(lt.lifetime.clone()),
            _ => None,
        })
        .collect();

    if lifetimes.len() > 1 {
        return Err(syn::Error::new_spanned(
            generics,
            "#[derive(FromRow)] supports at most one lifetime parameter on the struct",
        ));
    }

    let (row_lifetime, impl_generics_tokens) = if let Some(lt) = lifetimes.first() {
        let params = &generics.params;
        (quote! { #lt }, quote! { <#params> })
    } else {
        let lt = format_ident!("__rsql_row");
        let lt_token = syn::Lifetime::new(&format!("'{lt}"), proc_macro2::Span::call_site());
        if generics.params.is_empty() {
            (quote! { #lt_token }, quote! { <#lt_token> })
        } else {
            let params = &generics.params;
            (quote! { #lt_token }, quote! { <#lt_token, #params> })
        }
    };

    let body = match &data_struct.fields {
        Fields::Named(fields) => expand_named_fields(&crate_path, fields)?,
        Fields::Unnamed(fields) => expand_unnamed_fields(&crate_path, fields)?,
        Fields::Unit => quote! { ::core::result::Result::Ok(Self) },
    };

    Ok(quote! {
        impl #impl_generics_tokens #crate_path::FromRow<#row_lifetime> for #ident #ty_generics #where_clause {
            fn from_row(row: &#row_lifetime dyn #crate_path::Row) -> #crate_path::Result<Self> {
                #body
            }
        }
    })
}
