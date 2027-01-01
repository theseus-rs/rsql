//! Procedural macros for `rsql_driver`.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{
    Data, DeriveInput, Fields, FieldsNamed, FieldsUnnamed, GenericParam, LitInt, LitStr, Path,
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
    expand_from_row(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive `rsql_driver::FromBatch` for high-throughput columnar decoding directly from a
/// `ColumnBatch`.
///
/// Resolves column indices and binds typed `ColumnReader`s once per batch before scanning all rows
/// in a tight slice loop.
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
/// - `skip` — do not read from the batch; initialize with `Default::default()`.
///
/// Tuple structs decode fields positionally by ordinal index (`0`, `1`, ...).
#[proc_macro_derive(FromBatch, attributes(rsql))]
pub fn derive_from_batch(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_from_batch(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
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
                let lit_str: LitStr = meta.value()?.parse()?;
                crate_path = Some(lit_str.parse()?);
                Ok(())
            } else {
                Err(meta.error("unsupported struct-level #[rsql(...)] attribute"))
            }
        })?;
    }
    Ok(crate_path.map_or_else(|| quote! { ::rsql_driver }, |path| quote! { #path }))
}

fn parse_field_options(attrs: &[syn::Attribute], is_named: bool) -> syn::Result<FieldOptions> {
    let mut options = FieldOptions::default();

    for attr in attrs {
        if !attr.path().is_ident("rsql") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                let lit_str: LitStr = meta.value()?.parse()?;
                options.rename = Some(lit_str.value());
                Ok(())
            } else if meta.path.is_ident("column") {
                let lit_int: LitInt = meta.value()?.parse()?;
                options.column = Some(lit_int.base10_parse()?);
                Ok(())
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

    if options.rename.is_some() && !is_named {
        return Err(syn::Error::new_spanned(
            attrs.first(),
            "`rename` is only supported on named struct fields",
        ));
    }

    if options.rename.is_some() && options.column.is_some() {
        return Err(syn::Error::new_spanned(
            attrs.first(),
            "`rename` and `column` cannot be combined on the same field",
        ));
    }

    if options.skip
        && (options.flatten
            || options.rename.is_some()
            || options.column.is_some()
            || options.default)
    {
        return Err(syn::Error::new_spanned(
            attrs.first(),
            "`skip` cannot be combined with `flatten`, `rename`, `column`, or `default`",
        ));
    }

    if options.flatten && (options.rename.is_some() || options.column.is_some() || options.default)
    {
        return Err(syn::Error::new_spanned(
            attrs.first(),
            "`flatten` cannot be combined with `rename`, `column`, or `default`",
        ));
    }

    Ok(options)
}

fn expand_by_index(crate_path: &TokenStream2, idx: usize, default: bool) -> TokenStream2 {
    if default {
        quote! {
            if #idx < __rsql_row.len() {
                #crate_path::FromSql::from_row_opt(__rsql_row, #idx)?
                    .unwrap_or_else(::core::default::Default::default)
            } else {
                ::core::default::Default::default()
            }
        }
    } else {
        quote! {
            #crate_path::FromSql::from_row_at(__rsql_row, #idx)?
        }
    }
}

fn expand_by_name(crate_path: &TokenStream2, col_name: &str, default: bool) -> TokenStream2 {
    if default {
        quote! {
            match __rsql_row.schema().index_of(#col_name) {
                ::core::option::Option::Some(__idx) => {
                    #crate_path::FromSql::from_row_opt(__rsql_row, __idx)?
                        .unwrap_or_else(::core::default::Default::default)
                }
                ::core::option::Option::None => ::core::default::Default::default(),
            }
        }
    } else {
        quote! {
            {
                let __idx = __rsql_row.schema().index_of(#col_name).ok_or_else(|| {
                    #crate_path::Error::decode(
                        ::std::format!("column not found: {}", #col_name),
                    )
                })?;
                #crate_path::FromSql::from_row_at(__rsql_row, __idx)?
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
        let opts = parse_field_options(&field.attrs, true)?;
        let init_expr = if opts.skip {
            quote! { ::core::default::Default::default() }
        } else if opts.flatten {
            quote! { #crate_path::FromRow::from_row(__rsql_row)? }
        } else if let Some(col_idx) = opts.column {
            expand_by_index(crate_path, col_idx, opts.default)
        } else {
            let col_name = opts
                .rename
                .unwrap_or_else(|| field_ident.to_string().trim_start_matches("r#").to_string());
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
        let opts = parse_field_options(&field.attrs, false)?;
        let idx = opts.column.unwrap_or(pos);
        let init_expr = if opts.skip {
            quote! { ::core::default::Default::default() }
        } else if opts.flatten {
            quote! { #crate_path::FromRow::from_row(__rsql_row)? }
        } else {
            expand_by_index(crate_path, idx, opts.default)
        };
        inits.push(init_expr);
    }
    Ok(quote! { ::core::result::Result::Ok(Self(#(#inits,)*)) })
}

fn build_impl_generics_with_lifetime(
    generics: &syn::Generics,
    synthetic_name: &str,
    macro_name: &str,
) -> syn::Result<(syn::Lifetime, syn::Generics)> {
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
            format!("{macro_name} supports at most one lifetime parameter on the struct"),
        ));
    }

    let mut impl_gen = generics.clone();
    if let Some(lt) = lifetimes.into_iter().next() {
        Ok((lt, impl_gen))
    } else {
        let lt_ident = format_ident!("{synthetic_name}");
        let lt_token = syn::Lifetime::new(&format!("'{lt_ident}"), proc_macro2::Span::call_site());
        impl_gen.params.insert(
            0,
            GenericParam::Lifetime(syn::LifetimeParam::new(lt_token.clone())),
        );
        Ok((lt_token, impl_gen))
    }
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
    let (_, ty_generics, where_clause) = input.generics.split_for_impl();
    let (row_lifetime, impl_gen) =
        build_impl_generics_with_lifetime(&input.generics, "__rsql_row", "#[derive(FromRow)]")?;
    let (impl_generics, _, _) = impl_gen.split_for_impl();

    let body = match &data_struct.fields {
        Fields::Named(fields) => expand_named_fields(&crate_path, fields)?,
        Fields::Unnamed(fields) => expand_unnamed_fields(&crate_path, fields)?,
        Fields::Unit => quote! { ::core::result::Result::Ok(Self) },
    };

    Ok(quote! {
        impl #impl_generics #crate_path::FromRow<#row_lifetime> for #ident #ty_generics #where_clause {
            #[inline]
            fn from_row<__RsqlRow: #crate_path::Row + ?Sized>(
                __rsql_row: &#row_lifetime __RsqlRow,
            ) -> #crate_path::Result<Self> {
                #body
            }
        }
    })
}

fn expand_batch_field_binding(
    crate_path: &TokenStream2,
    reader_ident: &syn::Ident,
    field_ty: &syn::Type,
    opts: &FieldOptions,
    col_name_fallback: Option<&str>,
    positional_idx: Option<usize>,
) -> (TokenStream2, TokenStream2) {
    if opts.skip {
        return (quote! {}, quote! { ::core::default::Default::default() });
    }

    if let Some(col_idx) = opts.column.or(positional_idx) {
        if opts.default {
            let bind = quote! {
                let #reader_ident = if #col_idx < __rsql_batch.schema().len() {
                    ::core::option::Option::Some(
                        <#field_ty as #crate_path::FromColumn>::bind(
                            __rsql_batch.column(#col_idx)?
                        )?
                    )
                } else {
                    ::core::option::Option::None
                };
            };
            let read = quote! {
                match &#reader_ident {
                    ::core::option::Option::Some(__reader) => {
                        #crate_path::ColumnReader::get_opt(__reader, __rsql_row_idx)?
                            .unwrap_or_else(::core::default::Default::default)
                    }
                    ::core::option::Option::None => ::core::default::Default::default(),
                }
            };
            (bind, read)
        } else {
            let bind = quote! {
                let #reader_ident = <#field_ty as #crate_path::FromColumn>::bind(
                    __rsql_batch.column(#col_idx)?
                )?;
            };
            let read = quote! {
                #crate_path::ColumnReader::get(&#reader_ident, __rsql_row_idx)?
            };
            (bind, read)
        }
    } else {
        let col_name = opts
            .rename
            .as_deref()
            .or(col_name_fallback)
            .unwrap_or_default();
        if opts.default {
            let bind = quote! {
                let #reader_ident = match __rsql_batch.schema().index_of(#col_name) {
                    ::core::option::Option::Some(__idx) => ::core::option::Option::Some(
                        <#field_ty as #crate_path::FromColumn>::bind(
                            __rsql_batch.column(__idx)?
                        )?
                    ),
                    ::core::option::Option::None => ::core::option::Option::None,
                };
            };
            let read = quote! {
                match &#reader_ident {
                    ::core::option::Option::Some(__reader) => {
                        #crate_path::ColumnReader::get_opt(__reader, __rsql_row_idx)?
                            .unwrap_or_else(::core::default::Default::default)
                    }
                    ::core::option::Option::None => ::core::default::Default::default(),
                }
            };
            (bind, read)
        } else {
            let bind = quote! {
                let #reader_ident = {
                    let __idx = __rsql_batch.schema().index_of(#col_name).ok_or_else(|| {
                        #crate_path::Error::decode(
                            ::std::format!("column not found: {}", #col_name),
                        )
                    })?;
                    <#field_ty as #crate_path::FromColumn>::bind(
                        __rsql_batch.column(__idx)?
                    )?
                };
            };
            let read = quote! {
                #crate_path::ColumnReader::get(&#reader_ident, __rsql_row_idx)?
            };
            (bind, read)
        }
    }
}

fn expand_batch_fields(
    crate_path: &TokenStream2,
    fields: &Fields,
) -> syn::Result<(Vec<TokenStream2>, TokenStream2)> {
    match fields {
        Fields::Named(named) => {
            let mut bindings = Vec::with_capacity(named.named.len());
            let mut inits = Vec::with_capacity(named.named.len());
            for (pos, field) in named.named.iter().enumerate() {
                let Some(field_ident) = &field.ident else {
                    continue;
                };
                let opts = parse_field_options(&field.attrs, true)?;
                if opts.flatten {
                    return Err(syn::Error::new_spanned(
                        field,
                        "`flatten` is not supported by #[derive(FromBatch)]",
                    ));
                }
                let reader_ident = format_ident!("__rsql_col_{pos}");
                let fallback_name = field_ident.to_string().trim_start_matches("r#").to_string();
                let (bind, read) = expand_batch_field_binding(
                    crate_path,
                    &reader_ident,
                    &field.ty,
                    &opts,
                    Some(&fallback_name),
                    None,
                );
                bindings.push(bind);
                inits.push(quote! { #field_ident: #read });
            }
            Ok((bindings, quote! { Self { #(#inits,)* } }))
        }
        Fields::Unnamed(unnamed) => {
            let mut bindings = Vec::with_capacity(unnamed.unnamed.len());
            let mut inits = Vec::with_capacity(unnamed.unnamed.len());
            for (pos, field) in unnamed.unnamed.iter().enumerate() {
                let opts = parse_field_options(&field.attrs, false)?;
                if opts.flatten {
                    return Err(syn::Error::new_spanned(
                        field,
                        "`flatten` is not supported by #[derive(FromBatch)]",
                    ));
                }
                let reader_ident = format_ident!("__rsql_col_{pos}");
                let (bind, read) = expand_batch_field_binding(
                    crate_path,
                    &reader_ident,
                    &field.ty,
                    &opts,
                    None,
                    Some(pos),
                );
                bindings.push(bind);
                inits.push(read);
            }
            Ok((bindings, quote! { Self(#(#inits,)*) }))
        }
        Fields::Unit => Ok((Vec::new(), quote! { Self })),
    }
}

fn expand_from_batch(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let Data::Struct(data_struct) = &input.data else {
        return Err(syn::Error::new_spanned(
            input,
            "#[derive(FromBatch)] is only supported on structs",
        ));
    };

    let crate_path = parse_crate_path(&input.attrs)?;
    let ident = &input.ident;
    let (_, ty_generics, where_clause) = input.generics.split_for_impl();
    let (batch_lifetime, impl_gen) = build_impl_generics_with_lifetime(
        &input.generics,
        "__rsql_batch_lt",
        "#[derive(FromBatch)]",
    )?;
    let (impl_generics, _, _) = impl_gen.split_for_impl();

    let (bindings, construct) = expand_batch_fields(&crate_path, &data_struct.fields)?;

    Ok(quote! {
        impl #impl_generics #crate_path::FromBatch<#batch_lifetime> for #ident #ty_generics #where_clause {
            #[inline]
            fn visit_batch<__RsqlVisitFn>(
                __rsql_batch: &#batch_lifetime dyn #crate_path::ColumnBatch,
                mut __rsql_visit: __RsqlVisitFn,
            ) -> #crate_path::Result<()>
            where
                __RsqlVisitFn: ::core::ops::FnMut(Self) -> #crate_path::Result<()>,
            {
                let __rsql_num_rows = __rsql_batch.num_rows();
                #(#bindings)*
                for __rsql_row_idx in 0..__rsql_num_rows {
                    __rsql_visit(#construct)?;
                }
                ::core::result::Result::Ok(())
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_invalid_derive_inputs() {
        for (source, message) in [
            ("enum Choice { A }", "only supported on structs"),
            (
                "struct Pair<'a, 'b>(&'a str, &'b str);",
                "at most one lifetime",
            ),
            ("#[rsql(skip)] struct Record;", "unsupported struct-level"),
            ("struct Record(#[rsql(unknown)] i32);", "unsupported #[rsql"),
            (
                r#"struct Record(#[rsql(rename = "x")] i32);"#,
                "only supported on named",
            ),
            (
                r#"struct Record { #[rsql(rename = "x", column = 1)] n: i32 }"#,
                "`rename` and `column` cannot be combined",
            ),
            (
                "struct Record(#[rsql(skip, default)] i32);",
                "`skip` cannot be combined",
            ),
            (
                "struct Record(#[rsql(flatten, column = 0)] Nested);",
                "`flatten` cannot be combined",
            ),
        ] {
            let input: DeriveInput = syn::parse_str(source).expect("valid Rust syntax");
            for expand in [expand_from_row, expand_from_batch] {
                let error = expand(&input).expect_err("invalid derive input");
                assert!(error.to_string().contains(message), "{source}: {error}");
            }
        }
    }

    #[test]
    fn test_named_fields_without_identifiers_are_skipped() {
        // Only a programmatically constructed syntax tree can omit a named field's identifier.
        let mut fields: FieldsNamed = syn::parse_quote!({ extra: bool });
        fields.named.first_mut().expect("extra field").ident = None;
        let path = quote!(::rsql_driver);
        let row = expand_named_fields(&path, &fields).expect("row");
        assert_eq!(
            row.to_string(),
            quote!(::core::result::Result::Ok(Self {})).to_string()
        );

        let (bindings, init) = expand_batch_fields(&path, &Fields::Named(fields)).expect("batch");
        assert!(bindings.is_empty());
        assert_eq!(init.to_string(), quote!(Self {}).to_string());
    }

    #[test]
    fn test_flatten_only_supported_for_rows() {
        for source in [
            "#[derive(Debug)] struct Record { #[doc = \"nested\"] #[rsql(flatten)] inner: Nested }",
            "struct Record(#[rsql(skip)] i32, #[rsql(flatten)] Nested);",
        ] {
            let input: DeriveInput = syn::parse_str(source).expect("valid Rust syntax");
            let tokens = expand_from_row(&input).expect("flattened row");
            assert!(tokens.to_string().contains("from_row (__rsql_row)"));
            let error = expand_from_batch(&input).expect_err("invalid batch");
            assert_eq!(
                error.to_string(),
                "`flatten` is not supported by #[derive(FromBatch)]"
            );
        }
    }
}
