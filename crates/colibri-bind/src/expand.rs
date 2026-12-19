//! The expansion of `#[colibri::export]`, on `proc_macro2` so that it can be tested.

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream, Parser};
use syn::spanned::Spanned;
use syn::{
    Error, Fields, FnArg, Ident, ImplItem, ImplItemFn, Item, ItemEnum, ItemFn, ItemImpl,
    ItemStruct, Pat, Result, Signature, Token, Type, Visibility,
};

/// What the attribute says: `value`, `no_methods`, `crate = path`.
#[derive(Default)]
struct Options {
    value: Option<Span>,
    no_methods: Option<Span>,
    /// `realtime`, for a function: `@realtime` code may call it.
    realtime: Option<Span>,
    /// `io`, for a host class: an io class (`@io @host class`, real-time design 3.6).
    io: Option<Span>,
    runtime: Option<syn::Path>,
    /// `nested`, for `#[colibri::module]` only: allows a function below the crate root.
    nested: Option<Span>,
}

impl Parse for Options {
    fn parse(input: ParseStream) -> Result<Self> {
        let mut options = Options::default();
        while !input.is_empty() {
            if input.peek(Token![crate]) {
                let kw = input.parse::<Token![crate]>()?;
                if options.runtime.is_some() {
                    return Err(Error::new(kw.span(), "duplicate `crate` option"));
                }
                input.parse::<Token![=]>()?;
                options.runtime = Some(input.parse()?);
            } else {
                let word: Ident = input.parse()?;
                match word.to_string().as_str() {
                    "value" => {
                        if options.value.is_some() {
                            return Err(Error::new(word.span(), "duplicate `value` option"));
                        }
                        options.value = Some(word.span());
                    }
                    "no_methods" => {
                        if options.no_methods.is_some() {
                            return Err(Error::new(word.span(), "duplicate `no_methods` option"));
                        }
                        options.no_methods = Some(word.span());
                    }
                    "realtime" => {
                        if options.realtime.is_some() {
                            return Err(Error::new(word.span(), "duplicate `realtime` option"));
                        }
                        options.realtime = Some(word.span());
                    }
                    "io" => {
                        if options.io.is_some() {
                            return Err(Error::new(word.span(), "duplicate `io` option"));
                        }
                        options.io = Some(word.span());
                    }
                    "nested" => {
                        if options.nested.is_some() {
                            return Err(Error::new(word.span(), "duplicate `nested` option"));
                        }
                        options.nested = Some(word.span());
                    }
                    other => {
                        return Err(Error::new(
                            word.span(),
                            format!(
                                "unknown option `{other}`: the options are `value`, `no_methods`, `realtime`, `io` and `crate = path`"
                            ),
                        ));
                    }
                }
            }
            if input.is_empty() {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(options)
    }
}

/// The path of `colibri_runtime::__private`, which everything generated goes through.
struct Paths {
    private: TokenStream,
}

pub fn export(args: TokenStream, item: TokenStream) -> TokenStream {
    let parsed = Options::parse.parse2(args);
    let item_copy = item.clone();
    let result = parsed.and_then(|options| {
        if let Some(span) = options.nested {
            return Err(Error::new(
                span,
                "`nested` is for `#[colibri::module]`: `#[colibri::export]` takes `value`, `no_methods`, `realtime` and `crate = path`",
            ));
        }
        let parsed: Item = syn::parse2(item)?;
        let runtime = match &options.runtime {
            Some(path) => quote!(#path),
            None => quote!(::colibri_runtime),
        };
        let paths = Paths {
            private: quote!(#runtime::__private),
        };
        match parsed {
            Item::Struct(s) => {
                realtime_only_for_functions(
                    &options,
                    "a struct",
                    "mark its methods `#[colibri(realtime)]`",
                )?;
                export_struct(&options, &paths, s)
            }
            Item::Enum(e) => {
                io_only_for_classes(&options, "an enum")?;
                realtime_only_for_functions(&options, "an enum", "a value type is copied in and out of a call, so `@realtime` code cannot use it")?;
                export_enum(&options, &paths, e)
            }
            Item::Impl(i) => {
                io_only_for_classes(
                    &options,
                    "an `impl` block: write `#[colibri::export(io)]` on the struct and `#[colibri(io = \"accessor\")]` on its methods",
                )?;
                realtime_only_for_functions(
                    &options,
                    "an `impl` block",
                    "write `#[colibri(realtime)]` on each method that `@realtime` code may call",
                )?;
                export_impl(&options, &paths, i)
            }
            Item::Fn(f) => {
                io_only_for_classes(&options, "a function")?;
                export_fn(&options, f)
            }
            other => Err(Error::new_spanned(
                other,
                "`#[colibri::export]` goes on a struct, an enum, an `impl` block or a function",
            )),
        }
    });
    match result {
        Ok(tokens) => tokens,
        // The item stays, so that the editor still knows it and only one error shows.
        Err(error) => {
            let error = error.to_compile_error();
            let item = without_own_attrs(item_copy);
            quote!(#item #error)
        }
    }
}

/// The item with the macro's own `#[colibri(...)]` attributes (on fields and methods) taken
/// off, so that the compiler does not add "cannot find attribute `colibri`" to the error.
fn without_own_attrs(item: TokenStream) -> TokenStream {
    let own = |attrs: &mut Vec<syn::Attribute>| attrs.retain(|a| !a.path().is_ident("colibri"));
    match syn::parse2::<Item>(item.clone()) {
        Ok(Item::Struct(mut s)) => {
            s.fields.iter_mut().for_each(|f| own(&mut f.attrs));
            quote!(#s)
        }
        Ok(Item::Impl(mut i)) => {
            for member in &mut i.items {
                if let ImplItem::Fn(f) = member {
                    own(&mut f.attrs);
                }
            }
            quote!(#i)
        }
        _ => item,
    }
}

/// `io` marks a host class: it is refused on anything else.
fn io_only_for_classes(options: &Options, what: &str) -> Result<()> {
    match options.io {
        Some(span) => Err(Error::new(
            span,
            format!("`io` is for a host class (a struct), not for {what}"),
        )),
        None => Ok(()),
    }
}

fn only_value_allowed(options: &Options, what: &str) -> Result<()> {
    match options.value {
        Some(span) => Err(Error::new(
            span,
            format!("`value` is for a struct or an enum, not for {what}"),
        )),
        None => Ok(()),
    }
}

/// `realtime` marks a function; a method is marked `#[colibri(realtime)]` inside its `impl` block.
fn realtime_only_for_functions(options: &Options, what: &str, hint: &str) -> Result<()> {
    match options.realtime {
        Some(span) => Err(Error::new(
            span,
            format!("`realtime` is for a function, not for {what}: {hint}"),
        )),
        None => Ok(()),
    }
}

/// A realtime function takes no `Ctx`: through it a call can make host objects (a fresh object
/// that a `Handle` result would hide), call into scripts or wait (`run_async`), and compiled
/// `@realtime` code has no `Vm` to hand one over (real-time design 6.2, 8.3).
fn realtime_without_ctx(e: &Exported, realtime: bool) -> Result<()> {
    match &e.ctx {
        Some((_, ty)) if realtime => Err(Error::new_spanned(
            ty,
            format!(
                "`{}` is `realtime` and takes a `Ctx`: through it a call can make objects, call into scripts or wait, which `@realtime` code must not do; take what it needs as parameters, and fail with a panic",
                e.name
            ),
        )),
        _ => Ok(()),
    }
}

/// The `#[colibri(...)]` attributes of a method of an exported `impl`.
#[derive(Default)]
struct MethodMarks {
    /// `#[colibri(realtime)]`.
    realtime: Option<Span>,
    /// `#[colibri(io = "accessor")]`: the span and the accessor's name.
    io: Option<(Span, String)>,
}

/// The `#[colibri(realtime)]` and `#[colibri(io = "accessor")]` attributes of a method of an
/// exported `impl`, removed from the attributes (the compiler would not know them).
fn take_method_attrs(attrs: &mut Vec<syn::Attribute>) -> Result<MethodMarks> {
    let mut marks = MethodMarks::default();
    let mut kept = Vec::with_capacity(attrs.len());
    for attr in attrs.drain(..) {
        if !attr.path().is_ident("colibri") {
            kept.push(attr);
            continue;
        }
        let expected = "expected `#[colibri(realtime)]` or `#[colibri(io = \"accessor\")]`";
        let syn::Meta::List(list) = &attr.meta else {
            return Err(Error::new_spanned(&attr, expected));
        };
        // The first word names the option; what follows it (`= value`, a list) is its argument.
        let (word, rest) = (|input: ParseStream| -> Result<(Ident, TokenStream)> {
            Ok((input.parse()?, input.parse()?))
        })
        .parse2(list.tokens.clone())
        .map_err(|_| Error::new_spanned(&attr, expected))?;
        if word == "realtime" {
            if !rest.is_empty() {
                return Err(Error::new_spanned(&attr, expected));
            }
            if marks.realtime.is_some() {
                return Err(Error::new_spanned(
                    &attr,
                    "duplicate `#[colibri(realtime)]` attribute",
                ));
            }
            marks.realtime = Some(attr.span());
        } else if word == "io" {
            let value = (|input: ParseStream| -> Result<syn::LitStr> {
                input.parse::<Token![=]>()?;
                let lit: syn::LitStr = input.parse()?;
                if !input.is_empty() {
                    return Err(input.error("unexpected tokens after the accessor"));
                }
                Ok(lit)
            })
            .parse2(rest)
            .map_err(|_| {
                Error::new_spanned(
                    &attr,
                    "expected `#[colibri(io = \"accessor\")]`, the accessor a string",
                )
            })?;
            if marks.io.is_some() {
                return Err(Error::new_spanned(
                    &attr,
                    "duplicate `#[colibri(io = ...)]` attribute",
                ));
            }
            marks.io = Some((attr.span(), value.value()));
        } else {
            return Err(Error::new_spanned(
                &word,
                format!("unknown `#[colibri(...)]` option `{word}` on a method: {expected}"),
            ));
        }
    }
    if let (Some(span), Some(_)) = (marks.realtime, &marks.io) {
        return Err(Error::new(
            span,
            "`io` already implies `realtime`: an `@io(accessor)` method is realtime",
        ));
    }
    *attrs = kept;
    Ok(marks)
}

fn no_generics(generics: &syn::Generics, what: &str) -> Result<()> {
    if generics.params.is_empty() && generics.where_clause.is_none() {
        return Ok(());
    }
    Err(Error::new_spanned(
        generics,
        format!("{what} cannot be generic: Colibri sees one type, so export a concrete one"),
    ))
}

fn extract_doc(attrs: &[syn::Attribute]) -> Option<String> {
    let mut lines = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        let syn::Meta::NameValue(nv) = &attr.meta else {
            continue;
        };
        let syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(s),
            ..
        }) = &nv.value
        else {
            continue;
        };
        let text = s.value().replace("\r\n", "\n");
        for line in text.split('\n') {
            lines.push(line.strip_prefix(' ').unwrap_or(line).to_string());
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

// ---- structs and enums ----

#[derive(Clone, Debug)]
enum FieldDefault {
    Int(i64),
    UInt(u64),
    Float(f64),
    Bool(bool),
    Str(String),
    None,
}

impl FieldDefault {
    fn to_tokens(&self, private: &TokenStream) -> TokenStream {
        match self {
            FieldDefault::Int(v) => quote!(#private::DefaultValue::Int(#v)),
            FieldDefault::UInt(v) => quote!(#private::DefaultValue::UInt(#v)),
            FieldDefault::Float(v) => quote!(#private::DefaultValue::Float(#v)),
            FieldDefault::Bool(b) => quote!(#private::DefaultValue::Bool(#b)),
            FieldDefault::Str(s) => {
                quote!(#private::DefaultValue::Str(::std::string::String::from(#s)))
            }
            FieldDefault::None => quote!(#private::DefaultValue::None),
        }
    }
}

fn strip_expr_group(mut expr: &syn::Expr) -> &syn::Expr {
    while let syn::Expr::Group(g) = expr {
        expr = &g.expr;
    }
    expr
}

fn check_int_suffix(i: &syn::LitInt) -> Result<()> {
    match i.suffix() {
        "" | "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" | "isize" | "usize" => {
            Ok(())
        }
        other => Err(Error::new_spanned(
            i,
            format!("unsupported integer literal suffix `{other}` in `#[colibri(default = ...)]`"),
        )),
    }
}

fn check_float_suffix(f: &syn::LitFloat) -> Result<()> {
    match f.suffix() {
        "" | "f32" | "f64" => Ok(()),
        other => Err(Error::new_spanned(
            f,
            format!("unsupported float literal suffix `{other}` in `#[colibri(default = ...)]`"),
        )),
    }
}

fn parse_default_expr(expr: &syn::Expr) -> Result<FieldDefault> {
    match strip_expr_group(expr) {
        syn::Expr::Lit(syn::ExprLit { lit, .. }) => match lit {
            syn::Lit::Int(i) => {
                check_int_suffix(i)?;
                let n: u64 = i.base10_digits().parse().map_err(|_| {
                    Error::new_spanned(i, "integer default does not fit in 64 bits")
                })?;
                Ok(match i64::try_from(n) {
                    Ok(v) => FieldDefault::Int(v),
                    Err(_) => FieldDefault::UInt(n),
                })
            }
            syn::Lit::Float(f) => {
                check_float_suffix(f)?;
                let v: f64 = f.base10_digits().parse().map_err(|_| {
                    Error::new_spanned(f, "invalid float literal in `#[colibri(default = ...)]`")
                })?;
                if !v.is_finite() {
                    return Err(Error::new_spanned(f, "default float must be finite"));
                }
                Ok(FieldDefault::Float(v))
            }
            syn::Lit::Bool(b) => Ok(FieldDefault::Bool(b.value)),
            syn::Lit::Str(s) => Ok(FieldDefault::Str(s.value())),
            _ => Err(Error::new_spanned(
                expr,
                "a field default must be an `int`, `float`, `bool`, `str`, or `none` literal",
            )),
        },
        syn::Expr::Unary(syn::ExprUnary {
            op: syn::UnOp::Neg(_),
            expr: inner,
            ..
        }) => match strip_expr_group(inner) {
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Int(i),
                ..
            }) => {
                check_int_suffix(i)?;
                let n: u64 = i.base10_digits().parse().map_err(|_| {
                    Error::new_spanned(expr, "integer default does not fit in `i64`")
                })?;
                let v = i64::try_from(-(n as i128)).map_err(|_| {
                    Error::new_spanned(expr, "integer default does not fit in `i64`")
                })?;
                Ok(FieldDefault::Int(v))
            }
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Float(f),
                ..
            }) => {
                check_float_suffix(f)?;
                let v: f64 = f.base10_digits().parse().map_err(|_| {
                    Error::new_spanned(f, "invalid float literal in `#[colibri(default = ...)]`")
                })?;
                let v = -v;
                if !v.is_finite() {
                    return Err(Error::new_spanned(expr, "default float must be finite"));
                }
                let v = if v == 0.0 { 0.0 } else { v };
                Ok(FieldDefault::Float(v))
            }
            _ => Err(Error::new_spanned(
                expr,
                "a field default must be a literal (`int`, `float`, `bool`, `str`, or `none`)",
            )),
        },
        syn::Expr::Path(p) if p.qself.is_none() && p.path.is_ident("none") => {
            Ok(FieldDefault::None)
        }
        syn::Expr::Path(p) if p.qself.is_none() && p.path.is_ident("None") => {
            Err(Error::new_spanned(
                expr,
                "write `none` (lowercase) for an optional field default in `#[colibri(default = none)]`",
            ))
        }
        _ => Err(Error::new_spanned(
            expr,
            "a field default must be a literal (`int`, `float`, `bool`, `str`, or `none`)",
        )),
    }
}

fn parse_field_default(attrs: &mut Vec<syn::Attribute>) -> Result<Option<FieldDefault>> {
    let mut default = None;
    let mut kept = Vec::with_capacity(attrs.len());
    for attr in attrs.drain(..) {
        if !attr.path().is_ident("colibri") {
            kept.push(attr);
            continue;
        }
        let syn::Meta::List(list) = &attr.meta else {
            return Err(Error::new_spanned(
                &attr,
                "expected `#[colibri(default = <literal>)]`",
            ));
        };
        let parser = |input: ParseStream| -> Result<Option<FieldDefault>> {
            let mut found = None;
            while !input.is_empty() {
                let key: Ident = input.parse()?;
                match key.to_string().as_str() {
                    "default" => {
                        if found.is_some() {
                            return Err(Error::new(key.span(), "duplicate `default` option"));
                        }
                        input.parse::<Token![=]>()?;
                        let expr: syn::Expr = input.parse()?;
                        found = Some(parse_default_expr(&expr)?);
                    }
                    other => {
                        return Err(Error::new(
                            key.span(),
                            format!(
                                "unknown `#[colibri(...)]` option `{other}`: expected `default = <literal>`"
                            ),
                        ));
                    }
                }
                if input.is_empty() {
                    break;
                }
                input.parse::<Token![,]>()?;
            }
            Ok(found)
        };
        let parsed = parser.parse2(list.tokens.clone())?;
        let Some(val) = parsed else {
            return Err(Error::new_spanned(
                &attr,
                "expected `#[colibri(default = <literal>)]`",
            ));
        };
        if default.is_some() {
            return Err(Error::new_spanned(
                &attr,
                "duplicate `#[colibri(default = ...)]` attribute",
            ));
        }
        default = Some(val);
    }
    *attrs = kept;
    Ok(default)
}

fn reject_colibri_attrs(attrs: &[syn::Attribute], context: &str) -> Result<()> {
    if let Some(attr) = attrs.iter().find(|a| a.path().is_ident("colibri")) {
        return Err(Error::new_spanned(
            attr,
            format!("`#[colibri(...)]` attributes are not supported on {context}"),
        ));
    }
    Ok(())
}

fn export_struct(options: &Options, paths: &Paths, mut item: ItemStruct) -> Result<TokenStream> {
    no_generics(&item.generics, "an exported struct")?;
    let name = &item.ident;
    let private = &paths.private;
    let doc = extract_doc(&item.attrs);
    if options.value.is_none() {
        for field in &item.fields {
            reject_colibri_attrs(&field.attrs, "fields of a host class")?;
        }
        // An opaque host class: `describe` takes its methods from the exported `impl`. An io
        // class (`io`) is marked first, so its `@io(accessor)` methods find their class.
        let mark_io = options.io.map(|_| quote! { d.io(); });
        let describe = if options.no_methods.is_some() {
            quote! {
                #[allow(unused_variables)]
                fn describe(d: &mut #private::TypeBuilder<'_, Self>) { #mark_io }
            }
        } else {
            quote! {
                fn describe(d: &mut #private::TypeBuilder<'_, Self>) {
                    #mark_io
                    d.export(|__colibri_d| <Self as #private::ExportedMethods>::describe_methods(__colibri_d));
                }
            }
        };
        let doc_const = doc.as_ref().map(|d| {
            quote! { const DOC: ::core::option::Option<&'static str> = ::core::option::Option::Some(#d); }
        });
        let text = name.unraw().to_string();
        return Ok(quote! {
            #item
            impl #private::HostType for #name {
                const NAME: &'static str = #text;
                #doc_const
                #describe
            }
            impl #private::ExportTarget for #name {
                const NAME: &'static str = #text;
                const IS_VALUE: bool = false;
                fn borrow_shared(
                    cx: &mut #private::Cx<'_>,
                    value: &#private::Value,
                ) -> ::core::result::Result<#private::ExportReceiver<Self>, #private::HostFault> {
                    #private::host_borrow_shared::<Self>(cx, value, #text)
                }
                fn borrow_mut(
                    cx: &mut #private::Cx<'_>,
                    value: &#private::Value,
                ) -> ::core::result::Result<#private::ExportReceiver<Self>, #private::HostFault> {
                    #private::host_borrow_mut::<Self>(cx, value, #text)
                }
            }
        });
    }
    if let Some(span) = options.no_methods {
        return Err(Error::new(
            span,
            "`no_methods` is for a host class, not a `value` struct",
        ));
    }
    io_only_for_classes(options, "a `value` struct")?;
    let Fields::Named(fields) = &mut item.fields else {
        return Err(Error::new_spanned(
            &item.fields,
            "a `value` struct needs named fields: Colibri structs are `struct Name { field: type }`",
        ));
    };
    let mut defaults = Vec::with_capacity(fields.named.len());
    for field in &mut fields.named {
        if !matches!(field.vis, Visibility::Public(_)) {
            let ident = field.ident.as_ref().expect("named fields have names");
            let msg = format!(
                "the field `{ident}` must be `pub`: a `value` struct is converted field by field, and scripts see every field"
            );
            return Err(Error::new_spanned(&*field, msg));
        }
        defaults.push(parse_field_default(&mut field.attrs)?);
    }
    let names: Vec<Ident> = fields
        .named
        .iter()
        .map(|f| f.ident.clone().expect("named fields have names"))
        .collect();
    let types: Vec<Type> = fields.named.iter().map(|f| f.ty.clone()).collect();
    let text = name.unraw().to_string();
    let field_texts: Vec<String> = names.iter().map(|n| n.unraw().to_string()).collect();
    let indices: Vec<usize> = (0..names.len()).collect();
    let set_doc = doc.as_ref().map(|d| {
        quote! { reg.set_doc_of(::core::any::TypeId::of::<#name>(), #d); }
    });
    let has_defaults = defaults.iter().any(Option::is_some);
    let define_struct = if has_defaults {
        let default_tokens: Vec<TokenStream> = defaults
            .iter()
            .map(|d| match d {
                Some(val) => {
                    let tok = val.to_tokens(private);
                    quote!(::core::option::Option::Some(#tok))
                }
                None => quote!(::core::option::Option::None),
            })
            .collect();
        quote! {
            let fields = ::std::vec![
                #((#field_texts, <#types as #private::IntoColibri>::ty(reg), #default_tokens)),*
            ];
            let desc = reg.define_struct_of_with_defaults(::core::any::TypeId::of::<#name>(), #text, fields);
        }
    } else {
        quote! {
            let fields = ::std::vec![
                #((#field_texts, <#types as #private::IntoColibri>::ty(reg))),*
            ];
            let desc = reg.define_struct_of(::core::any::TypeId::of::<#name>(), #text, fields);
        }
    };
    Ok(quote! {
        #item
        impl #private::RefParam for #name {
            type Owned = #name;
        }
        impl #private::IntoColibri for #name {
            #[allow(unused_variables)]
            fn ty(reg: &mut #private::TypeRegistry) -> #private::TypeDesc {
                reg.describe_value_type(
                    ::core::any::TypeId::of::<#name>(),
                    #text,
                    ::core::any::type_name::<#name>(),
                    |reg| {
                        #define_struct
                        #set_doc
                        desc
                    },
                )
            }
            #[allow(unused_variables)]
            fn into_colibri(self, cx: &mut #private::Cx<'_>) -> #private::Value {
                let fields = ::std::vec![
                    #(<#types as #private::IntoColibri>::into_colibri(self.#names, cx)),*
                ];
                cx.new_struct_of(::core::any::TypeId::of::<#name>(), #text, fields)
            }
        }
        impl #private::FromColibri for #name {
            fn ty(reg: &mut #private::TypeRegistry) -> #private::TypeDesc {
                <Self as #private::IntoColibri>::ty(reg)
            }
            #[allow(unused_variables)]
            fn from_colibri(
                value: &#private::Value,
                cx: &mut #private::Cx<'_>,
            ) -> ::core::result::Result<Self, #private::Error> {
                let _depth = #private::Value::enter_convert_depth()?;
                ::core::result::Result::Ok(#name {
                    #(#names: <#types as #private::FromColibri>::from_colibri(
                        &#private::field(value, #indices, #text)?,
                        cx,
                    )?),*
                })
            }
        }
        impl #private::ExportTarget for #name {
            const NAME: &'static str = #text;
            const IS_VALUE: bool = true;
            fn borrow_shared(
                cx: &mut #private::Cx<'_>,
                value: &#private::Value,
            ) -> ::core::result::Result<#private::ExportReceiver<Self>, #private::HostFault> {
                #private::value_borrow_shared::<Self>(cx, value)
            }
            fn borrow_mut(
                _cx: &mut #private::Cx<'_>,
                _value: &#private::Value,
            ) -> ::core::result::Result<#private::ExportReceiver<Self>, #private::HostFault> {
                #private::value_borrow_mut::<Self>(#text)
            }
        }
    })
}

enum VariantShape<'a> {
    Unit,
    EmptyTuple,
    EmptyNamed,
    Tuple(Vec<&'a Type>),
    Named(Vec<(&'a Ident, &'a Type)>),
}

impl VariantShape<'_> {
    fn is_unit_like(&self) -> bool {
        matches!(
            self,
            VariantShape::Unit | VariantShape::EmptyTuple | VariantShape::EmptyNamed
        )
    }
}

fn export_enum(options: &Options, paths: &Paths, item: ItemEnum) -> Result<TokenStream> {
    if options.value.is_none() {
        return Err(Error::new_spanned(
            &item.ident,
            "an enum is exported by value: write `#[colibri::export(value)]`",
        ));
    }
    if let Some(span) = options.no_methods {
        return Err(Error::new(
            span,
            "`no_methods` is for a host class, not a `value` enum",
        ));
    }
    io_only_for_classes(options, "a `value` enum")?;
    no_generics(&item.generics, "an exported enum")?;
    let name = &item.ident;
    let private = &paths.private;
    let mut variants = Vec::new();
    for v in &item.variants {
        reject_colibri_attrs(&v.attrs, "enum variants")?;
        for f in &v.fields {
            reject_colibri_attrs(&f.attrs, "enum variant fields")?;
        }
        if let Some((_, discriminant)) = &v.discriminant {
            return Err(Error::new_spanned(
                discriminant,
                "an exported enum cannot give its variants numbers: Colibri identifies them by position",
            ));
        }
        let shape = match &v.fields {
            Fields::Unit => VariantShape::Unit,
            Fields::Unnamed(u) if u.unnamed.is_empty() => VariantShape::EmptyTuple,
            Fields::Named(n) if n.named.is_empty() => VariantShape::EmptyNamed,
            Fields::Unnamed(u) => VariantShape::Tuple(u.unnamed.iter().map(|f| &f.ty).collect()),
            Fields::Named(n) => VariantShape::Named(
                n.named
                    .iter()
                    .map(|f| (f.ident.as_ref().expect("named fields have names"), &f.ty))
                    .collect(),
            ),
        };
        variants.push((&v.ident, shape));
    }
    let doc = extract_doc(&item.attrs);
    let set_doc = doc.as_ref().map(|d| {
        quote! { reg.set_doc_of(::core::any::TypeId::of::<#name>(), #d); }
    });
    let text = name.unraw().to_string();
    let all_unit = variants.iter().all(|(_, shape)| shape.is_unit_like());

    let (ty_body, into_body, from_arms) = if all_unit {
        let variant_texts: Vec<String> = variants
            .iter()
            .map(|(v, _)| v.unraw().to_string())
            .collect();
        let mut into_arms = Vec::new();
        let mut from_arms = Vec::new();
        for (idx, (v_ident, shape)) in variants.iter().enumerate() {
            let index = idx as u32;
            let v_text = v_ident.unraw().to_string();
            let (pat, ctor) = match shape {
                VariantShape::Unit => (quote!(#name::#v_ident), quote!(#name::#v_ident)),
                VariantShape::EmptyTuple => (quote!(#name::#v_ident()), quote!(#name::#v_ident())),
                VariantShape::EmptyNamed => {
                    (quote!(#name::#v_ident {}), quote!(#name::#v_ident {}))
                }
                VariantShape::Tuple(_) | VariantShape::Named(_) => unreachable!(),
            };
            into_arms.push(quote! { #pat => #index, });
            from_arms.push(quote! {
                ::core::option::Option::Some(#index) => {
                    #private::check_enum_arity(value, 0usize, #text, #v_text)?;
                    ::core::result::Result::Ok(#ctor)
                }
            });
        }
        let ty_body = quote! {
            let desc = reg.define_enum_of(::core::any::TypeId::of::<#name>(), #text, &[#(#variant_texts),*]);
            #set_doc
            desc
        };
        let into_body = if variants.is_empty() {
            quote! { match self {} }
        } else {
            quote! {
                let index: u32 = match self {
                    #(#into_arms)*
                };
                cx.new_variant_of(::core::any::TypeId::of::<#name>(), #text, index)
            }
        };
        (ty_body, into_body, from_arms)
    } else {
        let mut variant_descs = Vec::new();
        let mut into_arms = Vec::new();
        let mut from_arms = Vec::new();
        for (idx, (v_ident, shape)) in variants.iter().enumerate() {
            let index = idx as u32;
            let v_text = v_ident.unraw().to_string();
            match shape {
                VariantShape::Unit => {
                    variant_descs.push(quote!(#private::EnumVariantDesc::unit(#v_text)));
                    into_arms.push(quote!(#name::#v_ident => (#index, ::std::vec::Vec::new()),));
                    from_arms.push(quote! {
                        ::core::option::Option::Some(#index) => {
                            #private::check_enum_arity(value, 0usize, #text, #v_text)?;
                            ::core::result::Result::Ok(#name::#v_ident)
                        }
                    });
                }
                VariantShape::EmptyTuple => {
                    variant_descs.push(quote!(#private::EnumVariantDesc::unit(#v_text)));
                    into_arms.push(quote!(#name::#v_ident() => (#index, ::std::vec::Vec::new()),));
                    from_arms.push(quote! {
                        ::core::option::Option::Some(#index) => {
                            #private::check_enum_arity(value, 0usize, #text, #v_text)?;
                            ::core::result::Result::Ok(#name::#v_ident())
                        }
                    });
                }
                VariantShape::EmptyNamed => {
                    variant_descs.push(quote!(#private::EnumVariantDesc::unit(#v_text)));
                    into_arms.push(quote!(#name::#v_ident {} => (#index, ::std::vec::Vec::new()),));
                    from_arms.push(quote! {
                        ::core::option::Option::Some(#index) => {
                            #private::check_enum_arity(value, 0usize, #text, #v_text)?;
                            ::core::result::Result::Ok(#name::#v_ident {})
                        }
                    });
                }
                VariantShape::Tuple(tys) => {
                    let arity = tys.len();
                    let bindings: Vec<Ident> = (0..arity)
                        .map(|i| format_ident!("__colibri_f{i}"))
                        .collect();
                    let field_indices: Vec<usize> = (0..arity).collect();
                    variant_descs.push(quote! {
                        #private::EnumVariantDesc::positional(
                            #v_text,
                            ::std::vec![#(<#tys as #private::IntoColibri>::ty(reg)),*],
                        )
                    });
                    into_arms.push(quote! {
                        #name::#v_ident(#(#bindings),*) => (
                            #index,
                            ::std::vec![
                                #(<#tys as #private::IntoColibri>::into_colibri(#bindings, cx)),*
                            ],
                        ),
                    });
                    from_arms.push(quote! {
                        ::core::option::Option::Some(#index) => {
                            #private::check_enum_arity(value, #arity, #text, #v_text)?;
                            ::core::result::Result::Ok(#name::#v_ident(
                                #(<#tys as #private::FromColibri>::from_colibri(
                                    &#private::enum_field(value, #field_indices, #text, #v_text)?,
                                    cx,
                                )?),*
                            ))
                        }
                    });
                }
                VariantShape::Named(fields) => {
                    let arity = fields.len();
                    let f_idents: Vec<&Ident> = fields.iter().map(|(id, _)| *id).collect();
                    let f_texts: Vec<String> =
                        f_idents.iter().map(|id| id.unraw().to_string()).collect();
                    let f_tys: Vec<&Type> = fields.iter().map(|(_, ty)| *ty).collect();
                    let bindings: Vec<Ident> = (0..arity)
                        .map(|i| format_ident!("__colibri_f{i}"))
                        .collect();
                    let field_indices: Vec<usize> = (0..arity).collect();
                    variant_descs.push(quote! {
                        #private::EnumVariantDesc::named(
                            #v_text,
                            ::std::vec![#((#f_texts, <#f_tys as #private::IntoColibri>::ty(reg))),*],
                        )
                    });
                    into_arms.push(quote! {
                        #name::#v_ident { #(#f_idents: #bindings),* } => (
                            #index,
                            ::std::vec![
                                #(<#f_tys as #private::IntoColibri>::into_colibri(#bindings, cx)),*
                            ],
                        ),
                    });
                    from_arms.push(quote! {
                        ::core::option::Option::Some(#index) => {
                            #private::check_enum_arity(value, #arity, #text, #v_text)?;
                            ::core::result::Result::Ok(#name::#v_ident {
                                #(#f_idents: <#f_tys as #private::FromColibri>::from_colibri(
                                    &#private::enum_field(value, #field_indices, #text, #v_text)?,
                                    cx,
                                )?),*
                            })
                        }
                    });
                }
            }
        }
        let ty_body = quote! {
            let variants = ::std::vec![#(#variant_descs),*];
            let desc = reg.define_data_enum_of(::core::any::TypeId::of::<#name>(), #text, variants);
            #set_doc
            desc
        };
        let into_body = quote! {
            let (index, payload): (u32, ::std::vec::Vec<#private::Value>) = match self {
                #(#into_arms)*
            };
            #private::make_enum_val(cx, ::core::any::TypeId::of::<#name>(), #text, index, payload)
        };
        (ty_body, into_body, from_arms)
    };

    Ok(quote! {
        #item
        impl #private::RefParam for #name {
            type Owned = #name;
        }
        impl #private::IntoColibri for #name {
            #[allow(unused_variables)]
            fn ty(reg: &mut #private::TypeRegistry) -> #private::TypeDesc {
                reg.describe_value_type(
                    ::core::any::TypeId::of::<#name>(),
                    #text,
                    ::core::any::type_name::<#name>(),
                    |reg| {
                        #ty_body
                    },
                )
            }
            #[allow(unused_variables)]
            fn into_colibri(self, cx: &mut #private::Cx<'_>) -> #private::Value {
                #into_body
            }
        }
        impl #private::FromColibri for #name {
            fn ty(reg: &mut #private::TypeRegistry) -> #private::TypeDesc {
                <Self as #private::IntoColibri>::ty(reg)
            }
            #[allow(unused_variables)]
            fn from_colibri(
                value: &#private::Value,
                cx: &mut #private::Cx<'_>,
            ) -> ::core::result::Result<Self, #private::Error> {
                let _depth = #private::Value::enter_convert_depth()?;
                match value.variant_index() {
                    #(#from_arms)*
                    other => ::core::result::Result::Err(#private::Error::Convert(
                        ::std::format!("expected a `{}` value, got variant {:?}", #text, other),
                    )),
                }
            }
        }
        impl #private::ExportTarget for #name {
            const NAME: &'static str = #text;
            const IS_VALUE: bool = true;
            fn borrow_shared(
                cx: &mut #private::Cx<'_>,
                value: &#private::Value,
            ) -> ::core::result::Result<#private::ExportReceiver<Self>, #private::HostFault> {
                #private::value_borrow_shared::<Self>(cx, value)
            }
            fn borrow_mut(
                _cx: &mut #private::Cx<'_>,
                _value: &#private::Value,
            ) -> ::core::result::Result<#private::ExportReceiver<Self>, #private::HostFault> {
                #private::value_borrow_mut::<Self>(#text)
            }
        }
    })
}

// ---- functions and methods ----

/// One exported function, as the generated code needs it.
struct Exported {
    /// The Colibri name.
    name: String,
    ident: Ident,
    /// `Some(mutable)` for a method.
    receiver: Option<bool>,
    /// The `&mut Ctx` parameter, as written (`cx: &mut colibri::Ctx`).
    ctx: Option<(Ident, Type)>,
    /// The other parameters, as written.
    params: Vec<(Ident, Type)>,
}

/// How a parameter reaches the host function: the type the closure takes, and the expression
/// that passes it on.
struct Lowered {
    /// The closure parameter's pattern: `mut` for the owner of a `&mut`.
    pat: TokenStream,
    ty: TokenStream,
    arg: TokenStream,
}

/// A reference parameter becomes an owned local of the type its trait names, which the call
/// borrows: `&str` from a `String`, `&[T]` from a `Vec<T>`, `&V` from the value, and `&T` /
/// `&mut T` of a host class from a `Ref<T>` / `RefMut<T>`, which hold the borrow flag for the
/// call. Anything else passes as written.
fn lower(paths: &Paths, ident: &Ident, ty: &Type) -> Result<Lowered> {
    let private = &paths.private;
    let Type::Reference(r) = strip(ty) else {
        return Ok(Lowered {
            pat: quote!(#ident),
            ty: quote!(#ty),
            arg: quote!(#ident),
        });
    };
    let elem = strip(&r.elem);
    let span = ty.span();
    if r.mutability.is_some() {
        if matches!(elem, Type::Slice(_)) || matches!(elem, Type::Path(p) if p.path.is_ident("str"))
        {
            return Err(Error::new_spanned(
                ty,
                "a `&mut str` or `&mut [T]` parameter cannot be exported: scripts pass copies, so a change would be lost; take `&str`, `&[T]` or an owned value",
            ));
        }
        Ok(Lowered {
            pat: quote_spanned!(span=> mut #ident),
            ty: quote_spanned!(span=> <#elem as #private::MutParam>::Owned),
            arg: quote!(&mut #ident),
        })
    } else {
        Ok(Lowered {
            pat: quote!(#ident),
            ty: quote_spanned!(span=> <#elem as #private::RefParam>::Owned),
            arg: quote!(&#ident),
        })
    }
}

/// The type without the invisible groups and parentheses a macro or a `(T)` leaves around it.
fn strip(mut ty: &Type) -> &Type {
    loop {
        match ty {
            Type::Group(g) => ty = &g.elem,
            Type::Paren(p) => ty = &p.elem,
            other => return other,
        }
    }
}

/// The first reference in a result type that a script could not hold: `&'static` ones are
/// copied out (`&'static str`, `&'static [T]`), every other one would borrow from the host.
fn borrowed_in(ty: &Type) -> Option<&Type> {
    match strip(ty) {
        Type::Reference(r) => {
            if r.lifetime.as_ref().is_some_and(|l| l.ident == "static") {
                borrowed_in(&r.elem)
            } else {
                Some(strip(ty))
            }
        }
        Type::Path(p) => p.path.segments.iter().find_map(|seg| match &seg.arguments {
            syn::PathArguments::AngleBracketed(a) => a.args.iter().find_map(|arg| match arg {
                syn::GenericArgument::Type(t) => borrowed_in(t),
                _ => None,
            }),
            _ => None,
        }),
        Type::Tuple(t) => t.elems.iter().find_map(borrowed_in),
        Type::Array(a) => borrowed_in(&a.elem),
        Type::Slice(a) => borrowed_in(&a.elem),
        _ => None,
    }
}

/// A result that borrows cannot be converted: the script's value would have to borrow from the host.
fn check_output(sig: &Signature) -> Result<()> {
    if let syn::ReturnType::Type(_, ty) = &sig.output
        && let Some(bad) = borrowed_in(ty)
    {
        return Err(Error::new_spanned(
            bad,
            format!(
                "`{}` returns a reference, which a script cannot hold: return an owned value (a copy, a `String`, a `Vec`, or a `Handle`); only `&'static` results are copied",
                sig.ident
            ),
        ));
    }
    Ok(())
}

fn is_ctx(ty: &Type, runtime: Option<&syn::Path>) -> bool {
    let Type::Reference(r) = strip(ty) else {
        return false;
    };
    if r.mutability.is_none() {
        return false;
    }
    let Type::Path(p) = strip(&r.elem) else {
        return false;
    };
    if p.qself.is_some() {
        return false;
    }
    let segs: Vec<&syn::PathSegment> = p.path.segments.iter().collect();
    let Some(last) = segs.last() else {
        return false;
    };
    if last.ident != "Ctx" {
        return false;
    }
    if segs.len() == 1 {
        return p.path.leading_colon.is_none();
    }
    let prev = &segs[segs.len() - 2].ident;
    if prev == "colibri" || prev == "colibri_runtime" {
        return true;
    }
    if let Some(rt) = runtime {
        let rt_segs: Vec<&syn::PathSegment> = rt.segments.iter().collect();
        let prefix = &segs[..segs.len() - 1];
        let is_relative_prefix = prefix.len() > rt_segs.len()
            && matches!(
                prefix[0].ident.to_string().as_str(),
                "crate" | "super" | "self"
            );
        if !rt_segs.is_empty()
            && (prefix.len() == rt_segs.len() || is_relative_prefix)
            && prefix[prefix.len() - rt_segs.len()..]
                .iter()
                .zip(rt_segs.iter())
                .all(|(a, b)| a.ident == b.ident)
        {
            return true;
        }
    }
    false
}

fn analyse(sig: &Signature, allow_receiver: bool, runtime: Option<&syn::Path>) -> Result<Exported> {
    let what = format!("`{}`", sig.ident);
    if let Some(span) = sig.asyncness.map(|t| t.span) {
        return Err(Error::new(
            span,
            format!("{what} is `async`, which cannot be exported"),
        ));
    }
    if let syn::Safety::Unsafe(unsafety) = &sig.safety {
        return Err(Error::new_spanned(
            unsafety,
            format!("{what} is `unsafe`, which cannot be exported"),
        ));
    }
    if let Some(abi) = &sig.abi {
        return Err(Error::new_spanned(
            abi,
            format!("{what} has an `extern` ABI, which cannot be exported"),
        ));
    }
    if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
        return Err(Error::new_spanned(
            &sig.generics,
            format!("{what} is generic: Colibri sees concrete types, so export a concrete wrapper"),
        ));
    }
    if let Some(v) = &sig.variadic {
        return Err(Error::new_spanned(v, format!("{what} is variadic")));
    }
    check_output(sig)?;
    let mut receiver = None;
    let mut ctx = None;
    let mut params = Vec::new();
    for (i, arg) in sig.inputs.iter().enumerate() {
        match arg {
            FnArg::Receiver(r) => {
                if !allow_receiver {
                    return Err(Error::new_spanned(
                        r,
                        format!("{what} is a function, not a method"),
                    ));
                }
                let syn::ReceiverKind::Reference(_, _, mutability) = &r.kind else {
                    return Err(Error::new_spanned(
                        r,
                        format!(
                            "{what} takes `self` by value: the host owns its objects, so take `&self` or `&mut self`"
                        ),
                    ));
                };
                receiver = Some(mutability.is_some());
            }
            FnArg::Typed(typed) => {
                let Pat::Ident(pat) = &*typed.pat else {
                    return Err(Error::new_spanned(
                        &typed.pat,
                        "an exported parameter needs a plain name: Colibri shows parameter names to scripts",
                    ));
                };
                if pat.by_ref.is_some() || pat.subpat.is_some() {
                    return Err(Error::new_spanned(
                        &typed.pat,
                        "an exported parameter needs a plain name",
                    ));
                }
                let first_after_receiver = i == usize::from(receiver.is_some());
                if first_after_receiver && is_ctx(&typed.ty, runtime) && ctx.is_none() {
                    ctx = Some((pat.ident.clone(), (*typed.ty).clone()));
                } else {
                    params.push((pat.ident.clone(), (*typed.ty).clone()));
                }
            }
        }
    }
    Ok(Exported {
        name: sig.ident.unraw().to_string(),
        ident: sig.ident.clone(),
        receiver,
        ctx,
        params,
    })
}

impl Exported {
    fn param_names(&self) -> Vec<String> {
        self.params
            .iter()
            .map(|(n, _)| n.unraw().to_string())
            .collect()
    }
}

fn export_impl(options: &Options, paths: &Paths, mut item: ItemImpl) -> Result<TokenStream> {
    only_value_allowed(options, "an `impl` block")?;
    if let Some(span) = options.no_methods {
        return Err(Error::new(
            span,
            "`no_methods` goes on the struct, not on its `impl` block",
        ));
    }
    let private = &paths.private;
    if let Some((path, _)) = &item.trait_ {
        return Err(Error::new_spanned(
            path,
            "export an inherent `impl` block: the methods of a trait are not exported",
        ));
    }
    no_generics(&item.generics, "an exported `impl` block")?;
    // `#[colibri(realtime)]` is ours: it is read here and does not stay on the method.
    let mut marks: Vec<MethodMarks> = Vec::new();
    for member in &mut item.items {
        if let ImplItem::Fn(f) = member {
            marks.push(take_method_attrs(&mut f.attrs)?);
        }
    }
    let self_ty = &item.self_ty;
    let mut describe = Vec::new();
    let mut marks = marks.into_iter();
    for member in &item.items {
        let ImplItem::Fn(f) = member else {
            continue;
        };
        let mark = marks.next().expect("one mark set for each method");
        if !matches!(f.vis, Visibility::Public(_)) {
            if let Some(span) = mark.realtime.or(mark.io.as_ref().map(|(s, _)| *s)) {
                return Err(Error::new(
                    span,
                    format!(
                        "`{}` is not `pub`, so it is not exported: `realtime` and `io` mark an exported method",
                        f.sig.ident
                    ),
                ));
            }
            continue;
        }
        describe.push(describe_member(
            paths,
            f,
            options.runtime.as_ref(),
            mark.realtime.is_some(),
            mark.io.as_ref().map(|(_, a)| a.as_str()),
        )?);
    }
    Ok(quote! {
        #item
        impl #private::ExportedMethods for #self_ty {
            #[allow(unused_variables)]
            fn describe_methods(d: &mut #private::ExportBuilder<'_, Self>) {
                #(#describe)*
            }
        }
    })
}

/// What a `realtime` export is checked against, as statements the compiler checks and never runs:
/// each parameter must be a `RealtimeParam` and the result a `RealtimeResult` (real-time
/// design 6.2). The error is the compiler's, at the type, with the trait's message.
fn realtime_checks(private: &TokenStream, params: &[&TokenStream], sig: &Signature) -> TokenStream {
    let result = match &sig.output {
        syn::ReturnType::Default => quote!(()),
        syn::ReturnType::Type(_, ty) => quote_spanned!(ty.span()=> #ty),
    };
    quote! {
        #(let _ = #private::realtime_param::<#params>;)*
        let _ = #private::realtime_result::<#result>;
    }
}

fn describe_member(
    paths: &Paths,
    f: &ImplItemFn,
    runtime: Option<&syn::Path>,
    realtime: bool,
    io: Option<&str>,
) -> Result<TokenStream> {
    let e = analyse(&f.sig, true, runtime)?;
    realtime_without_ctx(&e, realtime || io.is_some())?;
    let cfgs: Vec<&syn::Attribute> = f
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .collect();
    let doc_chain = extract_doc(&f.attrs).map(|doc| quote!(.doc(#doc)));
    let name = &e.name;
    let ident = &e.ident;
    let names = e.param_names();
    let lowered = e
        .params
        .iter()
        .map(|(n, t)| lower(paths, n, t))
        .collect::<Result<Vec<_>>>()?;
    let pats: Vec<&TokenStream> = lowered.iter().map(|l| &l.pat).collect();
    let types: Vec<&TokenStream> = lowered.iter().map(|l| &l.ty).collect();
    let args: Vec<&TokenStream> = lowered.iter().map(|l| &l.arg).collect();
    let ctx_param = e.ctx.as_ref().map(|(n, t)| quote!(#n: #t,));
    let ctx_arg = e.ctx.as_ref().map(|(n, _)| quote!(#n,));
    let doc_chain = if realtime {
        quote!(.realtime() #doc_chain)
    } else if let Some(accessor) = io {
        // An `@io(accessor)` method is realtime by it (`io_accessor` marks both).
        quote!(.io_accessor(#accessor) #doc_chain)
    } else {
        doc_chain.unwrap_or_default()
    };
    // The compile-time check of a realtime method, and the refusal of one on a value type. An io
    // accessor is checked where the interface is read (its signature is the accessor's, with views
    // that the Rust side spells as it likes), so only the refusal of a value type applies.
    let realtime_check = (realtime || io.is_some()).then(|| {
        let private = &paths.private;
        let checks = if realtime {
            realtime_checks(private, &types, &f.sig)
        } else {
            TokenStream::new()
        };
        let on_value = quote_spanned! {f.sig.ident.span()=>
            const {
                ::core::assert!(
                    !<Self as #private::ExportTarget>::IS_VALUE,
                    "`realtime` methods are for a host class: a method or static function of a value type cannot be `realtime` for now (a value is copied in and out of a call); mark a free function `#[colibri::export(realtime)]` instead"
                );
            }
        };
        quote! {
            #(#cfgs)*
            {
                #on_value
                #checks
            }
        }
    });
    Ok(match e.receiver {
        None => quote! {
            #realtime_check
            #(#cfgs)*
            d.static_fn(#name, [#(#names),*], |#ctx_param #(#pats: #types),*| {
                Self::#ident(#ctx_arg #(#args),*)
            })#doc_chain;
        },
        Some(mutable) => {
            let (method, this_ty) = if mutable {
                (format_ident!("method_mut"), quote!(&mut Self))
            } else {
                (format_ident!("method"), quote!(&Self))
            };
            // A value type is copied in and out of the script, so there is no object for a
            // `&mut self` method to change: refuse it when the program is built, not when the
            // script calls it.
            // The error points at the `&mut self` of the method.
            let private = &paths.private;
            let receiver_span = f.sig.receiver().map_or_else(Span::call_site, |r| r.span());
            let refuse_on_value = mutable.then(|| {
                let check = quote_spanned! {receiver_span=>
                    const {
                        ::core::assert!(
                            !<Self as #private::ExportTarget>::IS_VALUE,
                            "`&mut self` methods are not supported on a `#[colibri::export(value)]` type: take `&self` and return the new value, or export it as a host class"
                        );
                    }
                };
                quote! {
                    #(#cfgs)*
                    { #check }
                }
            });
            quote! {
                #refuse_on_value
                #realtime_check
                #(#cfgs)*
                d.#method(#name, [#(#names),*], |#ctx_param __colibri_this: #this_ty, #(#pats: #types),*| {
                    Self::#ident(__colibri_this, #ctx_arg #(#args),*)
                })#doc_chain;
            }
        }
    })
}

/// How `options.runtime` is spelled inside a generated child module, and whether that child
/// module needs `use super::*;` for a bare relative path like `my_rt`.
fn submodule_runtime(runtime: Option<&syn::Path>) -> (TokenStream, bool) {
    let Some(path) = runtime else {
        return (quote!(::colibri_runtime), false);
    };
    if path.leading_colon.is_some() || path.segments.first().is_some_and(|s| s.ident == "crate") {
        return (quote!(#path), false);
    }
    if path.segments.first().is_some_and(|s| s.ident == "super") {
        return (quote!(super::#path), false);
    }
    if path.segments.first().is_some_and(|s| s.ident == "self") {
        let mut rewritten = path.clone();
        let first = rewritten.segments.first_mut().expect("checked first");
        first.ident = Ident::new("super", first.ident.span());
        return (quote!(#rewritten), false);
    }
    (quote!(#path), true)
}

fn export_fn(options: &Options, item: ItemFn) -> Result<TokenStream> {
    only_value_allowed(options, "a function")?;
    if let Some(span) = options.no_methods {
        return Err(Error::new(span, "`no_methods` is for a host class"));
    }
    let e = analyse(&item.sig, false, options.runtime.as_ref())?;
    realtime_without_ctx(&e, options.realtime.is_some())?;
    let name = &e.name;
    let ident = &e.ident;
    let vis = &item.vis;
    let names = e.param_names();
    let module = ident;
    let has_refs = e
        .params
        .iter()
        .any(|(_, t)| matches!(strip(t), Type::Reference(_)));
    let (runtime, needs_super_import) = submodule_runtime(options.runtime.as_ref());
    let submod_paths = Paths {
        private: quote!(#runtime::__private),
    };
    // A function with reference parameters is called through a closure that owns them.
    let callee = if has_refs {
        let lowered = e
            .params
            .iter()
            .map(|(n, t)| lower(&submod_paths, n, t))
            .collect::<Result<Vec<_>>>()?;
        let pats: Vec<&TokenStream> = lowered.iter().map(|l| &l.pat).collect();
        let types: Vec<&TokenStream> = lowered.iter().map(|l| &l.ty).collect();
        let args: Vec<&TokenStream> = lowered.iter().map(|l| &l.arg).collect();
        let ctx_param = e.ctx.as_ref().map(|(n, t)| quote!(#n: #t,));
        let ctx_arg = e.ctx.as_ref().map(|(n, _)| quote!(#n,));
        quote!(|#ctx_param #(#pats: #types),*| super::#ident(#ctx_arg #(#args),*))
    } else {
        quote!(super::#ident)
    };
    let imports = (has_refs || needs_super_import).then(|| {
        quote!(
            #[allow(unused_imports)]
            use super::*;
        )
    });
    let doc = extract_doc(&item.attrs);
    let realtime = options.realtime.is_some();
    let mark = realtime.then(|| quote!(.realtime()));
    let reg_call = match &doc {
        Some(doc) => {
            quote!(#runtime::__private::register_exported(vm, #name, [#(#names),*], #callee).map(|r| r.doc(#doc)#mark))
        }
        None if realtime => {
            quote!(#runtime::__private::register_exported(vm, #name, [#(#names),*], #callee).map(|r| r.realtime()))
        }
        None => quote!(#runtime::__private::register_exported(vm, #name, [#(#names),*], #callee)),
    };
    let exp_call = match &doc {
        Some(doc) if !realtime => {
            quote!(#runtime::__private::register_exported_in_doc(module, #name, [#(#names),*], #callee, #doc))
        }
        None if !realtime => {
            quote!(#runtime::__private::register_exported_in(module, #name, [#(#names),*], #callee))
        }
        _ => {
            let doc = match &doc {
                Some(doc) => quote!(::core::option::Option::Some(#doc)),
                None => quote!(::core::option::Option::None),
            };
            quote!(#runtime::__private::register_exported_in_marked(module, #name, [#(#names),*], #callee, #doc, true))
        }
    };
    // A realtime function is checked where it is written: the compiler refuses a parameter or
    // a result that `@realtime` code could not pass or take (real-time design 6.2).
    let realtime_check = realtime.then(|| {
        let runtime = match &options.runtime {
            Some(path) => quote!(#path),
            None => quote!(::colibri_runtime),
        };
        let private = quote!(#runtime::__private);
        let lowered = e
            .params
            .iter()
            .map(|(n, t)| {
                lower(
                    &Paths {
                        private: private.clone(),
                    },
                    n,
                    t,
                )
            })
            .collect::<Result<Vec<_>>>();
        lowered.map(|lowered| {
            let types: Vec<&TokenStream> = lowered.iter().map(|l| &l.ty).collect();
            let checks = realtime_checks(&private, &types, &item.sig);
            quote!(const _: () = { #checks };)
        })
    });
    let realtime_check = realtime_check.transpose()?;
    Ok(quote! {
        #item
        #realtime_check
        #[allow(non_camel_case_types, dead_code)]
        #vis mod #module {
            #imports
            /// Registers the function with the `Vm`, with its Rust parameter names.
            pub fn register(
                vm: &mut #runtime::Vm,
            ) -> ::core::result::Result<#runtime::Registration<'_>, #runtime::Error> {
                #reg_call
            }
            /// Registers the function into a module: `module.add_fn(name::export)?`.
            pub fn export(
                module: &mut #runtime::HostModule<'_>,
            ) -> ::core::result::Result<(), #runtime::Error> {
                #exp_call
            }
        }
    })
}

// ---- the binding module ----

/// `#[colibri::module]`: checks `fn(&mut Module<'_>) -> Result<(), Error>`, keeps the function
/// and writes the hidden `__colibri_binding` module next to it.
pub fn module(args: TokenStream, item: TokenStream) -> TokenStream {
    let parsed = Options::parse.parse2(args);
    let item_copy = item.clone();
    let result = parsed.and_then(|options| {
        for (span, word) in [
            (options.value, "value"),
            (options.no_methods, "no_methods"),
            (options.realtime, "realtime"),
            (options.io, "io"),
        ] {
            if let Some(span) = span {
                return Err(Error::new(
                    span,
                    format!(
                        "`{word}` is for `#[colibri::export]`: `#[colibri::module]` takes only `crate = path`"
                    ),
                ));
            }
        }
        let nested = options.nested.is_some();
        let item: ItemFn = syn::parse2(item).map_err(|e| {
            Error::new(
                e.span(),
                "`#[colibri::module]` goes on a function: `fn name(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error>`",
            )
        })?;
        module_fn(item, options.runtime.as_ref(), nested)
    });
    match result {
        Ok(tokens) => tokens,
        Err(error) => {
            let error = error.to_compile_error();
            quote!(#item_copy #error)
        }
    }
}

const MODULE_SHAPE: &str =
    "a binding module is `fn name(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error>`";

/// The last segment of a type path, when it is one.
fn last_segment(ty: &Type) -> Option<&syn::PathSegment> {
    match strip(ty) {
        Type::Path(p) if p.qself.is_none() => p.path.segments.last(),
        _ => None,
    }
}

fn module_fn(item: ItemFn, runtime: Option<&syn::Path>, nested: bool) -> Result<TokenStream> {
    let sig = &item.sig;
    let ident = &sig.ident;
    if let Some(t) = &sig.asyncness {
        return Err(Error::new(t.span, "a binding module cannot be `async`"));
    }
    if let syn::Safety::Unsafe(t) = &sig.safety {
        return Err(Error::new_spanned(t, "a binding module cannot be `unsafe`"));
    }
    if let Some(abi) = &sig.abi {
        return Err(Error::new_spanned(
            abi,
            "a binding module cannot have an `extern` ABI",
        ));
    }
    if sig
        .generics
        .params
        .iter()
        .any(|p| !matches!(p, syn::GenericParam::Lifetime(_)))
        || sig.generics.where_clause.is_some()
    {
        return Err(Error::new_spanned(
            &sig.generics,
            format!("a binding module cannot be generic: {MODULE_SHAPE}"),
        ));
    }
    let mut inputs = sig.inputs.iter();
    let (Some(FnArg::Typed(param)), None) = (inputs.next(), inputs.next()) else {
        return Err(Error::new_spanned(
            &sig.inputs,
            format!("`{ident}` must take exactly one parameter, the module: {MODULE_SHAPE}"),
        ));
    };
    let is_module = matches!(strip(&param.ty), Type::Reference(r)
        if r.mutability.is_some()
            && last_segment(&r.elem).is_some_and(|s| s.ident == "Module" || s.ident == "HostModule"));
    if !is_module {
        return Err(Error::new_spanned(
            &param.ty,
            format!("the parameter must be `&mut colibri::Module<'_>`: {MODULE_SHAPE}"),
        ));
    }
    let returns_result = match &sig.output {
        syn::ReturnType::Type(_, ty) => last_segment(ty).is_some_and(|seg| {
            let syn::PathArguments::AngleBracketed(args) = &seg.arguments else {
                return false;
            };
            let types: Vec<&Type> = args
                .args
                .iter()
                .filter_map(|a| match a {
                    syn::GenericArgument::Type(t) => Some(t),
                    _ => None,
                })
                .collect();
            seg.ident == "Result"
                && types.len() == 2
                && matches!(strip(types[0]), Type::Tuple(t) if t.elems.is_empty())
                && last_segment(types[1]).is_some_and(|s| s.ident == "Error")
        }),
        syn::ReturnType::Default => false,
    };
    if !returns_result {
        return Err(Error::new_spanned(
            &sig.output,
            format!(
                "`{ident}` must return `Result<(), colibri::Error>`, because registering can fail: {MODULE_SHAPE}"
            ),
        ));
    }
    let name = ident.unraw().to_string();
    // The module sits next to the function, and a runner reaches it as `krate::__colibri_binding`.
    let root_check = (!nested).then(|| {
        quote_spanned! {ident.span()=>
            const _: () = {
                let path = ::core::module_path!().as_bytes();
                let mut i = 0;
                while i < path.len() {
                    if path[i] == b':' {
                        ::core::panic!(
                            "`#[colibri::module]` goes at the crate root: a runner finds the binding as `krate::__colibri_binding`"
                        );
                    }
                    i += 1;
                }
            };
        }
    });
    let (submod_runtime, needs_super_import) = submodule_runtime(runtime);
    let imports = needs_super_import.then(|| {
        quote! {
            #[allow(unused_imports)]
            use super::*;
        }
    });
    Ok(quote! {
        #item
        #root_check
        /// What a generated runner calls: `__colibri_binding::register(&mut vm, "native")`
        /// registers the binding under the import name the manifest chose.
        #[doc(hidden)]
        pub mod __colibri_binding {
            #imports
            /// The Rust name of the binding function. Informational: the import name is the
            /// manifest key.
            pub const NAME: &str = #name;
            /// Registers the binding's module under `name` in `vm`. A second registration
            /// under the same name is an error.
            pub fn register(
                vm: &mut #submod_runtime::Vm,
                name: &str,
            ) -> ::core::result::Result<(), #submod_runtime::Error> {
                #submod_runtime::__private::run_binding(vm, #name, name, super::#ident)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &str, item: &str) -> String {
        export(args.parse().unwrap(), item.parse().unwrap()).to_string()
    }

    fn error_of(args: &str, item: &str) -> String {
        let out = run(args, item);
        assert!(out.contains("compile_error"), "no error in: {out}");
        out
    }

    #[test]
    fn export_refuses_the_nested_option_of_module() {
        let out = error_of("nested", "pub struct P { pub x: f32 }");
        assert!(
            out.contains("`nested` is for `#[colibri::module]`"),
            "{out}"
        );
        let out = error_of("value, nested", "pub struct P { pub x: f32 }");
        assert!(out.contains("`nested` is for"), "{out}");
    }

    #[test]
    fn a_value_struct_converts_field_by_field_without_requiring_copy() {
        let out = run(
            "value",
            "#[derive(Clone, Copy)] pub struct Vec3 { pub x: f32, pub y: f32 }",
        );
        assert!(out.contains("define_struct"), "{out}");
        assert!(!out.contains("assert_copy"), "{out}");
        assert!(out.contains("new_struct"), "{out}");
        assert!(out.contains("colibri_runtime"), "{out}");
        assert!(!out.contains("compile_error"), "{out}");

        let non_copy = run(
            "value",
            "#[derive(Clone)] pub struct Config { pub host: String, pub ports: Vec<i64>, pub label: Option<String> }",
        );
        assert!(non_copy.contains("define_struct_of"), "{non_copy}");
        assert!(non_copy.contains("new_struct_of"), "{non_copy}");
        assert!(non_copy.contains("RefParam for Config"), "{non_copy}");
        assert!(!non_copy.contains("assert_copy"), "{non_copy}");
        assert!(!non_copy.contains("compile_error"), "{non_copy}");
    }

    #[test]
    fn a_private_field_is_an_error_naming_it() {
        let out = error_of("value", "struct P { pub x: f32, y: f32 }");
        assert!(out.contains("the field `y` must be `pub`"), "{out}");
    }

    #[test]
    fn value_structs_need_named_fields_and_no_generics() {
        assert!(error_of("value", "struct P(pub f32);").contains("named fields"));
        assert!(error_of("value", "struct P<T> { pub x: T }").contains("cannot be generic"));
    }

    #[test]
    fn enums_support_unit_and_payload_variants_without_numbers_and_by_value() {
        let ok = run("value", "enum Dir { North, South }");
        assert!(ok.contains("define_enum"), "{ok}");

        let tuple_enum = run("value", "enum E { Idle, Move(i64, String) }");
        assert!(tuple_enum.contains("define_data_enum_of"), "{tuple_enum}");
        assert!(
            tuple_enum.contains("EnumVariantDesc :: unit (\"Idle\")"),
            "{tuple_enum}"
        );
        assert!(
            tuple_enum.contains("EnumVariantDesc :: positional (\"Move\""),
            "{tuple_enum}"
        );
        assert!(tuple_enum.contains("make_enum_val"), "{tuple_enum}");
        assert!(!tuple_enum.contains("compile_error"), "{tuple_enum}");

        let named_enum = run(
            "value",
            "enum Msg { Resize { w: i64, cx: String }, Empty {}, Unit() }",
        );
        assert!(
            named_enum.contains("EnumVariantDesc :: named (\"Resize\""),
            "{named_enum}"
        );
        assert!(
            named_enum.contains("EnumVariantDesc :: unit (\"Empty\")"),
            "{named_enum}"
        );
        assert!(
            named_enum.contains("EnumVariantDesc :: unit (\"Unit\")"),
            "{named_enum}"
        );
        // Named field `cx` is bound to a hygienic name and does not shadow `cx`.
        assert!(named_enum.contains("cx : __colibri_f1"), "{named_enum}");
        assert!(!named_enum.contains("compile_error"), "{named_enum}");

        assert!(error_of("value", "enum E { A = 3 }").contains("cannot give its variants numbers"));
        assert!(error_of("", "enum E { A }").contains("exported by value"));
        assert!(
            error_of("value", "enum E { #[colibri(default = 1)] A(i64) }")
                .contains("not supported on enum variants")
        );
        assert!(
            error_of("value", "enum E { A(#[colibri(default = 1)] i64) }")
                .contains("not supported on enum variant fields")
        );
    }

    #[test]
    fn a_plain_struct_is_a_host_class() {
        let out = run("", "pub struct World { gravity: f32 }");
        assert!(out.contains("HostType"), "{out}");
        assert!(out.contains("ExportedMethods"), "{out}");
        let none = run("no_methods", "struct Tag;");
        assert!(!none.contains("ExportedMethods"), "{none}");
        assert!(error_of("value, no_methods", "struct P { pub x: f32 }").contains("no_methods"));
    }

    #[test]
    fn an_impl_exports_its_pub_fns_with_real_names() {
        let out = run(
            "",
            "impl World { pub fn new(gravity: f32) -> World { todo!() } pub fn step(&mut self, dt: f32) {} pub fn pos(&self, cx_free: i64) -> f32 { 0.0 } fn hidden(&self) {} }",
        );
        assert!(out.contains("static_fn (\"new\" , [\"gravity\"]"), "{out}");
        assert!(out.contains("method_mut (\"step\" , [\"dt\"]"), "{out}");
        assert!(out.contains("method (\"pos\" , [\"cx_free\"]"), "{out}");
        assert!(!out.contains("\"hidden\""), "{out}");
    }

    #[test]
    fn a_leading_context_is_passed_through_and_not_named() {
        let out = run(
            "",
            "impl World { pub fn spawn(&mut self, cx: &mut colibri::Ctx, n: i64) {} }",
        );
        assert!(out.contains("[\"n\"]"), "{out}");
        assert!(out.contains("cx : & mut colibri :: Ctx"), "{out}");
        assert!(
            out.contains("Self :: spawn (__colibri_this , cx , n)"),
            "{out}"
        );
    }

    #[test]
    fn methods_that_cannot_be_exported_say_why() {
        assert!(error_of("", "impl W { pub fn eat(self) {} }").contains("by value"));
        assert!(error_of("", "impl W { pub async fn f(&self) {} }").contains("async"));
        assert!(error_of("", "impl W { pub fn f<T>(&self, t: T) {} }").contains("generic"));
        assert!(
            error_of("", "impl W { pub fn f(&self, (a, b): (i64, i64)) {} }")
                .contains("plain name")
        );
        assert!(error_of("", "impl<T> W<T> { pub fn f(&self) {} }").contains("cannot be generic"));
        assert!(error_of("", "impl Show for W { pub fn f(&self) {} }").contains("inherent"));
        assert!(error_of("value", "impl W { }").contains("not for an `impl`"));
    }

    fn module_run(args: &str, item: &str) -> String {
        module(args.parse().unwrap(), item.parse().unwrap()).to_string()
    }

    #[test]
    fn a_function_module_has_an_export_that_registers_into_a_module() {
        let out = run("", "pub fn greet(who: &str) -> String { todo!() }");
        assert!(
            out.contains("pub fn export (module : & mut :: colibri_runtime :: HostModule"),
            "{out}"
        );
        assert!(
            out.contains("register_exported_in (module , \"greet\""),
            "{out}"
        );
    }

    #[test]
    fn a_binding_module_writes_name_and_register() {
        let out = module_run(
            "",
            "fn physics(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error> { Ok(()) }",
        );
        assert!(!out.contains("compile_error"), "{out}");
        assert!(out.contains("mod __colibri_binding"), "{out}");
        assert!(out.contains("const NAME : & str = \"physics\""), "{out}");
        assert!(
            out.contains("fn register (vm : & mut :: colibri_runtime :: Vm , name : & str ,)"),
            "{out}"
        );
        assert!(
            out.contains("run_binding (vm , \"physics\" , name , super :: physics)"),
            "{out}"
        );
        assert!(out.contains("goes at the crate root"), "{out}");
        let nested = module_run(
            "nested",
            "fn p(m: &mut Module<'_>) -> Result<(), Error> { Ok(()) }",
        );
        assert!(!nested.contains("goes at the crate root"), "{nested}");
        assert!(nested.contains("run_binding"), "{nested}");
        // The spellings a crate may use.
        for sig in [
            "pub fn p(m: &mut Module) -> Result<(), Error> { Ok(()) }",
            "fn p<'a>(m: &mut colibri::HostModule<'a>) -> ::core::result::Result<(), colibri_runtime::Error> { Ok(()) }",
        ] {
            let out = module_run("", sig);
            assert!(!out.contains("compile_error"), "{sig}: {out}");
        }
        let renamed = module_run(
            "crate = my::rt",
            "fn p(m: &mut Module<'_>) -> Result<(), Error> { Ok(()) }",
        );
        assert!(renamed.contains("my :: rt :: Vm"), "{renamed}");
    }

    #[test]
    fn a_binding_module_of_the_wrong_shape_says_the_shape() {
        for (item, why) in [
            (
                "fn p() -> Result<(), Error> { Ok(()) }",
                "exactly one parameter",
            ),
            (
                "fn p(m: &mut Module<'_>, n: i64) -> Result<(), Error> { Ok(()) }",
                "exactly one parameter",
            ),
            (
                "fn p(m: &Module<'_>) -> Result<(), Error> { Ok(()) }",
                "`&mut colibri::Module<'_>`",
            ),
            (
                "fn p(m: &mut Vm) -> Result<(), Error> { Ok(()) }",
                "`&mut colibri::Module<'_>`",
            ),
            (
                "fn p(m: Module<'_>) -> Result<(), Error> { Ok(()) }",
                "`&mut colibri::Module<'_>`",
            ),
            (
                "fn p(m: &mut Module<'_>) {}",
                "must return `Result<(), colibri::Error>`",
            ),
            (
                "fn p(m: &mut Module<'_>) -> Result<i64, Error> { todo!() }",
                "must return",
            ),
            (
                "fn p(m: &mut Module<'_>) -> Result<(), String> { todo!() }",
                "must return",
            ),
            (
                "fn p(m: &mut Module<'_>) -> Option<()> { todo!() }",
                "must return",
            ),
            (
                "fn p<T>(m: &mut Module<'_>) -> Result<(), Error> { Ok(()) }",
                "cannot be generic",
            ),
            (
                "async fn p(m: &mut Module<'_>) -> Result<(), Error> { Ok(()) }",
                "async",
            ),
            (
                "unsafe fn p(m: &mut Module<'_>) -> Result<(), Error> { Ok(()) }",
                "unsafe",
            ),
            ("struct S;", "goes on a function"),
        ] {
            let out = module_run("", item);
            assert!(out.contains("compile_error"), "{item}: {out}");
            assert!(out.contains(why), "{item}: {out}");
            // The function is kept, so the editor still knows it.
            if item.contains("fn p") {
                assert!(out.contains("fn p"), "{item}: {out}");
                assert!(!out.contains("mod __colibri_binding"), "{item}: {out}");
            }
        }
        let out = module_run(
            "value",
            "fn p(m: &mut Module<'_>) -> Result<(), Error> { Ok(()) }",
        );
        assert!(out.contains("takes only `crate = path`"), "{out}");
    }

    #[test]
    fn a_function_gets_a_registering_module_of_its_name() {
        let out = run("", "pub fn submit_job(x: f32, y: f32) -> i64 { 0 }");
        assert!(out.contains("mod submit_job"), "{out}");
        assert!(
            out.contains(
                "register_exported (vm , \"submit_job\" , [\"x\" , \"y\"] , super :: submit_job)"
            ),
            "{out}"
        );
        assert!(error_of("", "fn f<T>() {}").contains("generic"));
        assert!(error_of("", "fn f(self_: i64, (a, b): (i64, i64)) {}").contains("plain name"));
    }

    #[test]
    fn other_items_and_bad_options_are_errors() {
        assert!(error_of("", "const X: i64 = 1;").contains("struct, an enum"));
        assert!(error_of("shiny", "struct S;").contains("unknown option `shiny`"));
    }

    #[test]
    fn the_runtime_path_can_be_renamed() {
        let out = run(
            "value, crate = my::rt",
            "#[derive(Clone, Copy)] struct P { pub x: i64 }",
        );
        assert!(out.contains("my :: rt :: __private"), "{out}");
        assert!(!out.contains("colibri_runtime"), "{out}");
    }

    #[test]
    fn the_item_is_kept_next_to_an_error() {
        let out = error_of("value", "struct P { y: f32 }");
        assert!(out.contains("struct P"), "{out}");
    }

    #[test]
    fn a_str_parameter_is_a_string_local_that_is_borrowed() {
        let out = run("", "impl W { pub fn say(&self, text: &str) {} }");
        assert!(
            out.contains("text : < str as :: colibri_runtime :: __private :: RefParam > :: Owned"),
            "{out}"
        );
        assert!(
            out.contains("Self :: say (__colibri_this , & text)"),
            "{out}"
        );
        assert!(out.contains("[\"text\"]"), "{out}");
        assert!(!out.contains("compile_error"), "{out}");
    }

    #[test]
    fn a_slice_parameter_is_a_vec_local() {
        let out = run(
            "",
            "impl W { pub fn sum(&self, xs: &[f32]) -> f32 { 0.0 } }",
        );
        assert!(
            out.contains("< [f32] as :: colibri_runtime :: __private :: RefParam > :: Owned"),
            "{out}"
        );
        assert!(out.contains("Self :: sum (__colibri_this , & xs)"), "{out}");
    }

    #[test]
    fn a_class_parameter_borrows_shared_or_exclusive() {
        let out = run(
            "",
            "impl World { pub fn pos(&self, body: &Body) {} pub fn push(&mut self, body: &mut Body, by: f32) {} }",
        );
        assert!(
            out.contains("body : < Body as :: colibri_runtime :: __private :: RefParam > :: Owned"),
            "{out}"
        );
        assert!(
            out.contains("Self :: pos (__colibri_this , & body)"),
            "{out}"
        );
        assert!(out.contains("mut body : < Body as :: colibri_runtime :: __private :: MutParam > :: Owned , by : f32"), "{out}");
        assert!(
            out.contains("Self :: push (__colibri_this , & mut body , by)"),
            "{out}"
        );
    }

    #[test]
    fn a_static_fn_and_a_function_take_references_too() {
        let out = run("", "impl W { pub fn named(name: &str) -> W { todo!() } }");
        assert!(out.contains("Self :: named (& name)"), "{out}");
        let out = run(
            "",
            "pub fn join(a: &str, n: i64, b: &mut Body) -> i64 { 0 }",
        );
        assert!(
            out.contains("register_exported (vm , \"join\" , [\"a\" , \"n\" , \"b\"] , | a :"),
            "{out}"
        );
        assert!(out.contains("super :: join (& a , n , & mut b)"), "{out}");
        assert!(out.contains("use super :: *"), "{out}");
        // Without references the function itself is registered, as before.
        let plain = run("", "pub fn plain(a: i64) {}");
        assert!(plain.contains("super :: plain)"), "{plain}");
        assert!(!plain.contains("use super"), "{plain}");
    }

    #[test]
    fn value_types_and_enums_can_be_borrowed() {
        let out = run("value", "#[derive(Clone, Copy)] struct P { pub x: f32 }");
        assert!(out.contains("RefParam for P"), "{out}");
        let non_copy = run("value", "struct Config { pub host: String }");
        assert!(non_copy.contains("RefParam for Config"), "{non_copy}");
        let out = run("value", "enum E { A }");
        assert!(out.contains("RefParam for E"), "{out}");
    }

    #[test]
    fn a_context_is_still_not_a_parameter() {
        let out = run("", "impl W { pub fn f(&self, cx: &mut Ctx, s: &str) {} }");
        assert!(out.contains("[\"s\"]"), "{out}");
        assert!(
            out.contains("Self :: f (__colibri_this , cx , & s)"),
            "{out}"
        );
    }

    #[test]
    fn a_borrowing_result_says_to_return_an_owned_value() {
        for item in [
            "impl W { pub fn name(&self) -> &str { \"\" } }",
            "impl W { pub fn body(&self) -> &Body { todo!() } }",
            "impl W { pub fn new() -> &'a str { \"\" } }",
            "impl W { pub fn n(&self) -> Option<&str> { None } }",
            "impl W { pub fn n(&self) -> Result<&Body, String> { todo!() } }",
            "impl W { pub fn n(&self) -> (i64, &[i64]) { todo!() } }",
            "fn f() -> (&str) { \"\" }",
        ] {
            let out = error_of("", item);
            assert!(out.contains("return an owned value"), "{item}: {out}");
        }
    }

    #[test]
    fn a_static_result_is_copied_out_and_still_compiles() {
        let out = run("", "fn v() -> &'static str { \"v1\" }");
        assert!(!out.contains("compile_error"), "{out}");
        let out = run("", "fn v() -> &'static [i64] { &[] }");
        assert!(!out.contains("compile_error"), "{out}");
        let out = run(
            "",
            "impl W { pub fn v(&self) -> Option<&'static str> { None } }",
        );
        assert!(!out.contains("compile_error"), "{out}");
    }

    #[test]
    fn a_parenthesised_reference_parameter_is_still_lowered() {
        let out = run("", "impl W { pub fn f(&self, s: (&str)) {} }");
        assert!(out.contains("RefParam"), "{out}");
    }

    #[test]
    fn a_mutable_str_or_slice_is_refused() {
        let out = error_of("", "impl W { pub fn f(&self, s: &mut str) {} }");
        assert!(out.contains("`&mut str` or `&mut [T]`"), "{out}");
        assert!(error_of("", "fn f(s: &mut [i64]) {}").contains("`&mut str` or `&mut [T]`"));
        assert!(
            error_of("", "impl W { pub fn f(&self, s: &mut (str)) {} }")
                .contains("`&mut str` or `&mut [T]`")
        );
        assert!(error_of("", "fn f(s: &mut ([i64])) {}").contains("`&mut str` or `&mut [T]`"));
    }

    #[test]
    fn a_mutable_receiver_is_checked_at_build_time_against_a_value_type() {
        let shared = run("", "impl World { pub fn pos(&self) -> f32 { 0.0 } }");
        assert!(!shared.contains("IS_VALUE"), "{shared}");
        let mutable = run("", "impl World { pub fn step(&mut self, dt: f32) {} }");
        assert!(mutable.contains(":: core :: assert !"), "{mutable}");
        assert!(
            mutable.contains(":: colibri_runtime :: __private :: ExportTarget > :: IS_VALUE"),
            "{mutable}"
        );
        assert!(
            mutable.contains("methods are not supported on a `#[colibri::export(value)]` type"),
            "{mutable}"
        );
    }

    #[test]
    fn method_parameter_named_this_uses_hygienic_receiver() {
        let out = run(
            "",
            "impl W { pub fn f(&self, this: i64) {} pub fn g(&mut self, cx: &mut Ctx, this: &str) {} }",
        );
        let file: syn::File = syn::parse_str(&out).expect("valid Rust");
        let export_impl = file
            .items
            .iter()
            .find_map(|item| match item {
                Item::Impl(imp) if imp.trait_.is_some() => Some(imp),
                _ => None,
            })
            .expect("ExportedMethods impl");
        let describe_fn = match &export_impl.items[0] {
            ImplItem::Fn(f) => f,
            other => panic!("expected fn, got {}", quote!(#other)),
        };
        // `f`, then the build-time check of `g` (`&mut self`) and `g`.
        assert_eq!(describe_fn.block.stmts.len(), 3);
        let rendered = quote!(#describe_fn).to_string();
        assert!(
            rendered.contains("| __colibri_this : & Self , this : i64 |"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Self :: f (__colibri_this , this)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("| cx : & mut Ctx , __colibri_this : & mut Self , this :"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Self :: g (__colibri_this , cx , & this)"),
            "{rendered}"
        );
    }

    #[test]
    fn cfg_attributes_on_impl_methods_propagate_to_registration() {
        let out = run(
            "",
            "impl W { #[cfg(unix)] pub fn foo(&self) {} #[cfg(feature = \"extra\")] #[cfg(not(windows))] pub fn bar() {} }",
        );
        let file: syn::File = syn::parse_str(&out).expect("valid Rust");
        let export_impl = file
            .items
            .iter()
            .find_map(|item| match item {
                Item::Impl(imp) if imp.trait_.is_some() => Some(imp),
                _ => None,
            })
            .expect("ExportedMethods impl");
        let describe_fn = match &export_impl.items[0] {
            ImplItem::Fn(f) => f,
            other => panic!("expected fn, got {}", quote!(#other)),
        };
        assert_eq!(describe_fn.block.stmts.len(), 2);

        let syn::Stmt::Expr(syn::Expr::MethodCall(call_foo), Some(_)) = &describe_fn.block.stmts[0]
        else {
            let stmt = &describe_fn.block.stmts[0];
            panic!("expected method call stmt: {}", quote!(#stmt));
        };
        assert_eq!(call_foo.method, "method");
        assert_eq!(call_foo.attrs.len(), 1);
        assert!(call_foo.attrs[0].path().is_ident("cfg"));
        assert!(
            quote!(#call_foo).to_string().contains("# [cfg (unix)]"),
            "{}",
            quote!(#call_foo)
        );

        let syn::Stmt::Expr(syn::Expr::MethodCall(call_bar), Some(_)) = &describe_fn.block.stmts[1]
        else {
            let stmt = &describe_fn.block.stmts[1];
            panic!("expected static_fn call stmt: {}", quote!(#stmt));
        };
        assert_eq!(call_bar.method, "static_fn");
        assert_eq!(call_bar.attrs.len(), 2);
        assert!(call_bar.attrs.iter().all(|a| a.path().is_ident("cfg")));
    }

    #[test]
    fn is_ctx_rejects_unrelated_paths_and_accepts_colibri_paths() {
        // Unrelated multi-segment path is kept as a regular parameter, not treated as Ctx.
        let unrelated = run("", "impl W { pub fn f(&self, cx: &mut my_app::Ctx) {} }");
        assert!(unrelated.contains("[\"cx\"]"), "{unrelated}");
        assert!(unrelated.contains("MutParam > :: Owned"), "{unrelated}");
        let unrelated_paren = run("", "fn f(cx: &mut (my_app::Ctx)) {}");
        assert!(unrelated_paren.contains("[\"cx\"]"), "{unrelated_paren}");

        // Valid Ctx spellings (including parenthesised) are stripped from script params.
        for (args, sig) in [
            ("", "fn f(cx: &mut Ctx, a: i64) {}"),
            ("", "fn f(cx: &mut colibri::Ctx, a: i64) {}"),
            ("", "fn f(cx: &mut colibri_runtime::Ctx, a: i64) {}"),
            ("", "fn f(cx: &mut ::colibri_runtime::Ctx, a: i64) {}"),
            ("", "fn f(cx: &mut (colibri::Ctx), a: i64) {}"),
            ("crate = my_rt", "fn f(cx: &mut my_rt::Ctx, a: i64) {}"),
            (
                "crate = my_engine::rt",
                "fn f(cx: &mut my_engine::rt::Ctx, a: i64) {}",
            ),
        ] {
            let out = run(args, sig);
            assert!(out.contains("[\"a\"]"), "{sig}: {out}");
            assert!(!out.contains("[\"cx\""), "{sig}: {out}");
        }
    }

    #[test]
    fn duplicate_macro_options_return_an_error() {
        assert!(error_of("value, value", "struct S { pub x: i64 }").contains("duplicate `value`"));
        assert!(error_of("no_methods, no_methods", "struct S;").contains("duplicate `no_methods`"));
        assert!(error_of("crate = a, crate = b", "struct S;").contains("duplicate `crate`"));
        assert!(
            error_of("value, crate = a, value", "struct S { pub x: i64 }")
                .contains("duplicate `value`")
        );

        let mod_dup_crate = module_run(
            "crate = a, crate = b",
            "fn p(m: &mut Module<'_>) -> Result<(), Error> { Ok(()) }",
        );
        assert!(mod_dup_crate.contains("compile_error"), "{mod_dup_crate}");
        assert!(
            mod_dup_crate.contains("duplicate `crate`"),
            "{mod_dup_crate}"
        );

        let mod_dup_nested = module_run(
            "nested, nested",
            "fn p(m: &mut Module<'_>) -> Result<(), Error> { Ok(()) }",
        );
        assert!(mod_dup_nested.contains("compile_error"), "{mod_dup_nested}");
        assert!(
            mod_dup_nested.contains("duplicate `nested`"),
            "{mod_dup_nested}"
        );
    }

    #[test]
    fn relative_crate_path_resolves_inside_generated_submodules() {
        let out = run("crate = my_rt", "pub fn plain(a: i64) {}");
        let file: syn::File = syn::parse_str(&out).expect("valid Rust");
        let submod = file
            .items
            .iter()
            .find_map(|item| match item {
                Item::Mod(m) if m.ident == "plain" => Some(m),
                _ => None,
            })
            .expect("generated module `plain`");
        let items = &submod.content.as_ref().expect("inline mod").1;
        assert!(
            items.iter().any(|i| matches!(
                i,
                Item::Use(u) if quote!(#u).to_string().contains("use super :: *")
            )),
            "{out}"
        );
        let mod_tokens = quote!(#submod).to_string();
        assert!(mod_tokens.contains("my_rt :: Vm"), "{mod_tokens}");
        assert!(
            mod_tokens.contains("my_rt :: __private :: register_exported"),
            "{mod_tokens}"
        );

        // `self::` and `super::` prefixes are shifted for the child module.
        let self_out = run("crate = self::my_rt", "pub fn plain(a: i64) {}");
        assert!(self_out.contains("super :: my_rt :: Vm"), "{self_out}");
        let super_out = run("crate = super::my_rt", "pub fn plain(a: i64) {}");
        assert!(
            super_out.contains("super :: super :: my_rt :: Vm"),
            "{super_out}"
        );

        // `#[colibri::module(crate = my_rt)]` also brings `super::*` into `__colibri_binding`.
        let mod_out = module_run(
            "crate = my_rt",
            "fn tools(m: &mut my_rt::Module<'_>) -> Result<(), my_rt::Error> { Ok(()) }",
        );
        let mod_file: syn::File = syn::parse_str(&mod_out).expect("valid Rust");
        let binding_mod = mod_file
            .items
            .iter()
            .find_map(|item| match item {
                Item::Mod(m) if m.ident == "__colibri_binding" => Some(m),
                _ => None,
            })
            .expect("generated module `__colibri_binding`");
        let binding_items = &binding_mod.content.as_ref().expect("inline mod").1;
        assert!(
            binding_items.iter().any(|i| matches!(
                i,
                Item::Use(u) if quote!(#u).to_string().contains("use super :: *")
            )),
            "{mod_out}"
        );
    }

    #[test]
    fn doc_comments_propagate_to_exported_items_and_methods() {
        let out = run(
            "",
            r#"
            /// A point in 2D space.
            #[colibri::export(value)]
            pub struct Pt { pub x: f32, pub y: f32 }
            "#,
        );
        // Note: attributes inside the snippet are parsed as part of the struct item.
        let _ = out;

        let fn_out = run(
            "",
            "/// Adds two numbers.\n///\n/// Returns their sum.\npub fn add(a: i64, b: i64) -> i64 { a + b }",
        );
        assert!(
            fn_out.contains(". doc (\"Adds two numbers.\\n\\nReturns their sum.\")"),
            "{fn_out}"
        );
        assert!(fn_out.contains("register_exported_in_doc"), "{fn_out}");

        let impl_out = run(
            "",
            "impl Pt {\n/// Builds a point.\npub fn origin() -> Pt { Pt { x: 0.0, y: 0.0 } }\n/// Length.\npub fn len(&self) -> f32 { 0.0 }\n}",
        );
        assert!(impl_out.contains("ExportBuilder"), "{impl_out}");
        assert!(
            impl_out.contains(". doc (\"Builds a point.\")"),
            "{impl_out}"
        );
        assert!(impl_out.contains(". doc (\"Length.\")"), "{impl_out}");

        let class_out = run("", "/// World state.\npub struct World;");
        assert!(
            class_out.contains("const DOC : :: core :: option :: Option < & 'static str > = :: core :: option :: Option :: Some (\"World state.\")"),
            "{class_out}"
        );
        assert!(
            class_out.contains("impl :: colibri_runtime :: __private :: ExportTarget for World"),
            "{class_out}"
        );

        let val_out = run(
            "value",
            "/// A 2D vector.\npub struct Vec2 { pub x: f32, pub y: f32 }",
        );
        assert!(val_out.contains("set_doc_of"), "{val_out}");
        assert!(
            val_out.contains("impl :: colibri_runtime :: __private :: ExportTarget for Vec2"),
            "{val_out}"
        );
    }

    #[test]
    fn value_struct_field_defaults_parse_strip_attribute_and_reject_invalid() {
        let out = run(
            "value",
            r#"
            pub struct Config {
                #[doc = "Host name."]
                #[colibri(default = "localhost")]
                pub host: String,
                #[colibri(default = 8080)]
                pub port: i64,
                #[colibri(default = -4)]
                pub offset: i64,
                #[colibri(default = 1.5)]
                pub scale: f64,
                #[colibri(default = -0.25)]
                pub bias: f64,
                #[colibri(default = false)]
                pub tls: bool,
                #[colibri(default = none)]
                pub tag: Option<String>,
                pub required: i64,
            }
            "#,
        );
        assert!(!out.contains("compile_error"), "{out}");
        assert!(out.contains("define_struct_of_with_defaults"), "{out}");
        assert!(out.contains("DefaultValue :: Str"), "{out}");
        assert!(out.contains("DefaultValue :: Int (8080"), "{out}");
        assert!(out.contains("DefaultValue :: Int (- 4"), "{out}");
        assert!(out.contains("DefaultValue :: Float (1.5"), "{out}");
        assert!(out.contains("DefaultValue :: Float (- 0.25"), "{out}");
        assert!(out.contains("DefaultValue :: Bool (false)"), "{out}");
        assert!(out.contains("DefaultValue :: None"), "{out}");
        // `#[colibri(...)]` was stripped from the emitted struct definition, while `#[doc]` stays.
        let file: syn::File = syn::parse_str(&out).expect("valid Rust");
        let Item::Struct(s) = &file.items[0] else {
            panic!("expected struct");
        };
        for f in &s.fields {
            assert!(
                !f.attrs.iter().any(|a| a.path().is_ident("colibri")),
                "colibri attr was not stripped: {out}"
            );
        }
        assert!(
            s.fields
                .iter()
                .next()
                .unwrap()
                .attrs
                .iter()
                .any(|a| a.path().is_ident("doc"))
        );

        // Invalid `#[colibri(...)]` usages produce clear compile errors.
        assert!(
            error_of(
                "value",
                "pub struct S { #[colibri(default = 1 + 2)] pub x: i64 }"
            )
            .contains("must be a literal")
        );
        assert!(
            error_of(
                "value",
                "pub struct S { #[colibri(default = None)] pub x: Option<i64> }"
            )
            .contains("lowercase")
        );
        assert!(
            error_of("value", "pub struct S { #[colibri(foo = 1)] pub x: i64 }")
                .contains("unknown `#[colibri(...)]` option")
        );
        assert!(
            error_of(
                "value",
                "pub struct S { #[colibri(default = 1)] #[colibri(default = 2)] pub x: i64 }"
            )
            .contains("duplicate")
        );
        assert!(
            error_of("", "pub struct HostObj { #[colibri(default = 1)] x: i64 }")
                .contains("not supported on fields of a host class")
        );
    }

    #[test]
    fn realtime_marks_a_function_and_checks_its_signature() {
        let out = run("realtime", "pub fn gain(x: f64, h: &Meter) -> f64 { x }");
        assert!(!out.contains("compile_error"), "{out}");
        // The mark is the registration's, in both ways to register.
        assert!(out.contains("r . realtime ()"), "{out}");
        assert!(out.contains("register_exported_in_marked"), "{out}");
        // Every parameter and the result is checked by the compiler, never run.
        assert!(out.contains("realtime_param :: < f64 >"), "{out}");
        assert!(
            out.contains("realtime_param :: < < Meter as :: colibri_runtime :: __private :: RefParam > :: Owned >"),
            "{out}"
        );
        assert!(out.contains("realtime_result :: < f64 >"), "{out}");
        // A function without the option has none of it.
        let plain = run("", "pub fn gain(x: f64) -> f64 { x }");
        assert!(!plain.contains("realtime"), "{plain}");
    }

    #[test]
    fn io_marks_a_host_class_and_its_methods_name_the_accessor() {
        let out = run("io", "pub struct Io;");
        assert!(!out.contains("compile_error"), "{out}");
        // The class is marked before its methods are described, with and without methods.
        assert!(out.contains("d . io () ;"), "{out}");
        assert!(out.contains("describe_methods"), "{out}");
        let bare = run("io, no_methods", "pub struct Io;");
        assert!(
            bare.contains("d . io () ;") && !bare.contains("describe_methods"),
            "{bare}"
        );
        // A class without the option is not marked.
        assert!(!run("", "pub struct Io;").contains("d . io ()"));
        let out = run(
            "",
            "impl Io { #[colibri(io = \"frames\")] pub fn frames(&self) -> i64 { 0 } \
             #[colibri(io = \"event_id\")] pub fn key(&self, e: i64) -> i64 { e } \
             #[colibri(realtime)] pub fn poke(&self) -> i64 { 0 } \
             pub fn plain(&self) -> i64 { 0 } }",
        );
        assert!(!out.contains("compile_error"), "{out}");
        assert!(out.contains(". io_accessor (\"frames\")"), "{out}");
        assert!(out.contains(". io_accessor (\"event_id\")"), "{out}");
        assert_eq!(out.matches("io_accessor").count(), 2, "{out}");
        // The attribute is the macro's: it does not stay on the method.
        assert!(!out.contains("# [colibri"), "{out}");
        // An accessor method is realtime without writing `realtime`, and its parameters are not
        // held to the `RealtimeParam` check (the accessor's signature is checked with the interface).
        assert!(!out.contains("realtime_param"), "{out}");
    }

    #[test]
    fn io_is_refused_where_it_has_no_meaning() {
        for (args, item, what) in [
            (
                "io, value",
                "pub struct P { pub x: f32 }",
                "a `value` struct",
            ),
            ("io, value", "pub enum E { A }", "an enum"),
            ("io", "pub fn f() {}", "a function"),
            ("io", "impl Io { pub fn f(&self) {} }", "an `impl` block"),
        ] {
            let out = error_of(args, item);
            assert!(
                out.contains("`io` is for a host class") && out.contains(what),
                "{what}: {out}"
            );
        }
        let out = error_of("io", "pub enum E { A }");
        assert!(out.contains("`io` is for a host class"), "{out}");
        let out = error_of("io, io", "pub struct Io;");
        assert!(out.contains("duplicate `io` option"), "{out}");
    }

    #[test]
    fn a_method_io_attribute_is_checked() {
        for (attr, msg) in [
            (
                "#[colibri(io)]",
                "expected `#[colibri(io = \\\"accessor\\\")]`",
            ),
            ("#[colibri(io = 3)]", "the accessor a string"),
            ("#[colibri(io = \"a\", realtime)]", "the accessor a string"),
            (
                "#[colibri(io = \"frames\")] #[colibri(io = \"tempo\")]",
                "duplicate `#[colibri(io = ...)]`",
            ),
            (
                "#[colibri(io = \"frames\")] #[colibri(realtime)]",
                "`io` already implies `realtime`",
            ),
        ] {
            let out = error_of(
                "",
                &format!("impl Io {{ {attr} pub fn f(&self) -> i64 {{ 0 }} }}"),
            );
            assert!(out.contains(msg), "{attr}: {out}");
        }
        // A method that is not exported cannot be marked.
        let out = error_of(
            "",
            "impl Io { #[colibri(io = \"frames\")] fn f(&self) -> i64 { 0 } }",
        );
        assert!(out.contains("is not `pub`"), "{out}");
        // A `Ctx` is as refused for an accessor as for a realtime method.
        let out = error_of(
            "",
            "impl Io { #[colibri(io = \"frames\")] pub fn f(&self, cx: &mut Ctx) -> i64 { 0 } }",
        );
        assert!(out.contains("takes a `Ctx`"), "{out}");
    }

    #[test]
    fn module_refuses_the_io_option() {
        let out = module(
            "io".parse().unwrap(),
            "fn m(m: &mut Module<'_>) -> Result<(), Error> { Ok(()) }"
                .parse()
                .unwrap(),
        )
        .to_string();
        assert!(out.contains("`io` is for `#[colibri::export]`"), "{out}");
    }

    #[test]
    fn realtime_is_for_functions_and_methods_only() {
        let out = error_of("realtime", "pub struct Meter;");
        assert!(
            out.contains("`realtime` is for a function, not for a struct"),
            "{out}"
        );
        let out = error_of("value, realtime", "pub struct P { pub x: f32 }");
        assert!(
            out.contains("`realtime` is for a function, not for a struct"),
            "{out}"
        );
        let out = error_of("realtime", "enum Dir { North }");
        assert!(out.contains("not for an enum"), "{out}");
        let out = error_of(
            "realtime",
            "impl Meter { pub fn level(&self) -> f64 { 0.0 } }",
        );
        assert!(out.contains("not for an `impl` block"), "{out}");
        assert!(out.contains("#[colibri(realtime)]"), "{out}");
        let out = module(
            "realtime".parse().unwrap(),
            "fn m(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error> { Ok(()) }"
                .parse()
                .unwrap(),
        )
        .to_string();
        assert!(
            out.contains("`realtime` is for `#[colibri::export]`"),
            "{out}"
        );
        let out = error_of("realtime, realtime", "pub fn f() {}");
        assert!(out.contains("duplicate `realtime` option"), "{out}");
    }

    #[test]
    fn a_method_is_marked_with_colibri_realtime_and_the_attribute_does_not_stay() {
        let out = run(
            "",
            "impl Meter { #[colibri(realtime)] pub fn level(&self) -> f64 { 0.0 } pub fn label(&self) -> String { String::new() } }",
        );
        assert!(!out.contains("compile_error"), "{out}");
        // The attribute is the macro's own: left on the method, rustc would not know it.
        assert!(!out.contains("# [colibri (realtime)]"), "{out}");
        assert!(out.contains(". realtime ()"), "{out}");
        // Only the marked method is checked and marked: one mark, one result check.
        assert_eq!(out.matches(". realtime ()").count(), 1, "{out}");
        assert_eq!(out.matches("realtime_result ::").count(), 1, "{out}");
        assert!(out.contains("realtime_result :: < f64 >"), "{out}");
        // A marked method of a value type is refused when the program is built.
        assert!(out.contains("IS_VALUE"), "{out}");
    }

    #[test]
    fn the_item_kept_next_to_an_error_loses_the_macros_own_attributes() {
        // Left on, they would add "cannot find attribute `colibri`" to the one error.
        let out = error_of(
            "",
            "impl Meter { #[colibri(realtime)] fn private(&self) {} }",
        );
        assert!(!out.contains("# [colibri (realtime)]"), "{out}");
        assert!(out.contains("fn private"), "{out}");
        let out = error_of(
            "",
            "pub struct P { #[colibri(default = 1)] pub x: i64, pub y: Vec<&str> }",
        );
        assert!(!out.contains("# [colibri (default"), "{out}");
        assert!(out.contains("pub struct P"), "{out}");
    }

    #[test]
    fn a_realtime_function_or_method_takes_no_ctx() {
        // Through a `Ctx` a call could make a fresh object and return its `Handle`, or wait.
        let out = error_of(
            "realtime",
            "pub fn make(cx: &mut colibri::Ctx<'_>, x: f64) -> Handle<Meter> { todo!() }",
        );
        assert!(
            out.contains("`make` is `realtime` and takes a `Ctx`"),
            "{out}"
        );
        let out = error_of(
            "",
            "impl Meter { #[colibri(realtime)] pub fn level(&self, cx: &mut Ctx<'_>) -> f64 { 0.0 } }",
        );
        assert!(
            out.contains("`level` is `realtime` and takes a `Ctx`"),
            "{out}"
        );
        // Without the mark a `Ctx` is fine.
        let out = run(
            "",
            "pub fn make(cx: &mut colibri::Ctx<'_>, x: f64) -> f64 { x }",
        );
        assert!(!out.contains("compile_error"), "{out}");
        let out = run(
            "",
            "impl Meter { pub fn level(&self, cx: &mut Ctx<'_>) -> f64 { 0.0 } }",
        );
        assert!(!out.contains("compile_error"), "{out}");
    }

    #[test]
    fn a_method_attribute_must_be_realtime_and_on_an_exported_method() {
        let out = error_of(
            "",
            "impl Meter { #[colibri(default = 1)] pub fn f(&self) {} }",
        );
        assert!(
            out.contains("unknown `#[colibri(...)]` option `default` on a method"),
            "{out}"
        );
        let out = error_of("", "impl Meter { #[colibri] pub fn f(&self) {} }");
        assert!(out.contains("expected `#[colibri(realtime)]`"), "{out}");
        let out = error_of(
            "",
            "impl Meter { #[colibri(realtime)] #[colibri(realtime)] pub fn f(&self) {} }",
        );
        assert!(out.contains("duplicate `#[colibri(realtime)]`"), "{out}");
        let out = error_of(
            "",
            "impl Meter { #[colibri(realtime)] fn private(&self) {} }",
        );
        assert!(out.contains("is not `pub`, so it is not exported"), "{out}");
    }
}
