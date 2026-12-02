use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Attribute, Data, DeriveInput, Expr, Fields, Ident, LitStr, Meta, Token};

#[derive(Default)]
struct FormFieldAttrs {
    label: Option<(LitStr, Span)>,
    prompt: Option<(LitStr, Span)>,
    secure: Option<Span>,
    range: Option<(Expr, Span)>,
    step: Option<(Expr, Span)>,
    skip: Option<Span>,
}

enum FormFieldOption {
    Label(LitStr, Span),
    Prompt(LitStr, Span),
    Secure(Span),
    Range(Expr, Span),
    Step(Expr, Span),
    Skip(Span),
}

impl Parse for FormFieldOption {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let key: Ident = input.parse()?;
        let span = key.span();
        match key.to_string().as_str() {
            "label" => {
                input.parse::<Token![=]>()?;
                let value: LitStr = input.parse().map_err(|_| {
                    syn::Error::new(
                        span,
                        "expected string literal for `#[form(label = \"...\")]`",
                    )
                })?;
                Ok(Self::Label(value, span))
            }
            "prompt" => {
                input.parse::<Token![=]>()?;
                let value: LitStr = input.parse().map_err(|_| {
                    syn::Error::new(
                        span,
                        "expected string literal for `#[form(prompt = \"...\")]`",
                    )
                })?;
                Ok(Self::Prompt(value, span))
            }
            "secure" => {
                if input.peek(Token![=]) {
                    return Err(syn::Error::new(
                        span,
                        "`#[form(secure)]` is a flag and does not take a value",
                    ));
                }
                Ok(Self::Secure(span))
            }
            "range" => {
                input.parse::<Token![=]>()?;
                let value: Expr = input.parse().map_err(|_| {
                    syn::Error::new(span, "expected range expression for `#[form(range = ...)]`")
                })?;
                Ok(Self::Range(value, span))
            }
            "step" => {
                input.parse::<Token![=]>()?;
                let value: Expr = input.parse().map_err(|_| {
                    syn::Error::new(span, "expected step expression for `#[form(step = ...)]`")
                })?;
                Ok(Self::Step(value, span))
            }
            "skip" => {
                if input.peek(Token![=]) {
                    return Err(syn::Error::new(
                        span,
                        "`#[form(skip)]` is a flag and does not take a value",
                    ));
                }
                Ok(Self::Skip(span))
            }
            unknown => Err(syn::Error::new(
                span,
                format!(
                    "unknown `#[form(...)]` option `{unknown}`; expected one of: \
                     `label`, `prompt`, `secure`, `range`, `step`, `skip`"
                ),
            )),
        }
    }
}

fn parse_field_attrs(attrs: &[Attribute]) -> syn::Result<FormFieldAttrs> {
    let mut parsed = FormFieldAttrs::default();

    for attr in attrs {
        if !attr.path().is_ident("form") {
            continue;
        }
        let Meta::List(list) = &attr.meta else {
            return Err(syn::Error::new_spanned(
                attr,
                "expected `#[form(...)]` with one or more field options",
            ));
        };
        let options =
            list.parse_args_with(Punctuated::<FormFieldOption, Token![,]>::parse_terminated)?;
        if options.is_empty() {
            return Err(syn::Error::new_spanned(
                attr,
                "`#[form(...)]` requires at least one option",
            ));
        }

        for option in options {
            match option {
                FormFieldOption::Label(text, span) => {
                    if parsed.label.replace((text, span)).is_some() {
                        return Err(syn::Error::new(
                            span,
                            "duplicate `#[form(label = ...)]` option",
                        ));
                    }
                }
                FormFieldOption::Prompt(text, span) => {
                    if parsed.prompt.replace((text, span)).is_some() {
                        return Err(syn::Error::new(
                            span,
                            "duplicate `#[form(prompt = ...)]` option",
                        ));
                    }
                }
                FormFieldOption::Secure(span) => {
                    if parsed.secure.replace(span).is_some() {
                        return Err(syn::Error::new(span, "duplicate `#[form(secure)]` option"));
                    }
                }
                FormFieldOption::Range(expr, span) => {
                    if parsed.range.replace((expr, span)).is_some() {
                        return Err(syn::Error::new(
                            span,
                            "duplicate `#[form(range = ...)]` option",
                        ));
                    }
                }
                FormFieldOption::Step(expr, span) => {
                    if parsed.step.replace((expr, span)).is_some() {
                        return Err(syn::Error::new(
                            span,
                            "duplicate `#[form(step = ...)]` option",
                        ));
                    }
                }
                FormFieldOption::Skip(span) => {
                    if parsed.skip.replace(span).is_some() {
                        return Err(syn::Error::new(span, "duplicate `#[form(skip)]` option"));
                    }
                }
            }
        }
    }

    if let Some(skip_span) = parsed.skip
        && (parsed.label.is_some()
            || parsed.prompt.is_some()
            || parsed.secure.is_some()
            || parsed.range.is_some()
            || parsed.step.is_some())
    {
        return Err(syn::Error::new(
            skip_span,
            "`#[form(skip)]` cannot be combined with other `#[form(...)]` field options",
        ));
    }

    if let Some(secure_span) = parsed.secure
        && (parsed.range.is_some() || parsed.step.is_some())
    {
        return Err(syn::Error::new(
            secure_span,
            "`#[form(secure)]` cannot be combined with `range` or `step`",
        ));
    }

    Ok(parsed)
}

fn expand_field(
    field: &syn::Field,
    waterui: &TokenStream2,
) -> syn::Result<Option<(TokenStream2, TokenStream2)>> {
    let field_attrs = parse_field_attrs(&field.attrs)?;
    if field_attrs.skip.is_some() {
        return Ok(None);
    }

    let field_name = field
        .ident
        .as_ref()
        .expect("named struct field must have an identifier");
    let field_type = &field.ty;

    let label_lit = field_attrs.label.map_or_else(
        || {
            let raw_name = field_name.to_string();
            let stripped = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
            let title = snake_to_title_case(stripped);
            LitStr::new(&title, field_name.span())
        },
        |(text, _)| text,
    );

    let (view_type, mut view_expr) = if field_attrs.secure.is_some() {
        (
            quote! {
                #waterui::form::secure::SecureField<#waterui::component::label::TitleLabel>
            },
            quote! {
                #waterui::form::secure::SecureField::new(
                    #label_lit,
                    &<#field_type as #waterui::form::secure::SecureFormField>::into_secure_binding(
                        &projected.#field_name,
                    ),
                )
            },
        )
    } else {
        (
            quote! {
                <#field_type as #waterui::FormBuilder>::View<#waterui::component::label::TitleLabel>
            },
            quote! {
                <#field_type as #waterui::FormBuilder>::view(
                    &projected.#field_name,
                    #label_lit,
                )
            },
        )
    };

    if let Some((prompt_lit, _)) = field_attrs.prompt {
        view_expr = quote! { (#view_expr).prompt(#prompt_lit) };
    }
    if let Some((range_expr, _)) = field_attrs.range {
        view_expr = quote! { (#view_expr).range(#range_expr) };
    }
    if let Some((step_expr, _)) = field_attrs.step {
        view_expr = quote! { (#view_expr).step(#step_expr) };
    }

    Ok(Some((view_type, view_expr)))
}

pub fn expand_derive(input: &DeriveInput, waterui: &TokenStream2) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let fields = match &input.data {
        Data::Struct(data_struct) => match &data_struct.fields {
            Fields::Named(fields) => &fields.named,
            _ => {
                return Err(syn::Error::new_spanned(
                    input,
                    "FormBuilder can only be derived for structs with named fields",
                ));
            }
        },
        _ => {
            return Err(syn::Error::new_spanned(
                input,
                "FormBuilder can only be derived for structs",
            ));
        }
    };

    let mut view_types = Vec::new();
    let mut field_views = Vec::new();

    for field in fields {
        if let Some((view_type, view_expr)) = expand_field(field, waterui)? {
            view_types.push(view_type);
            field_views.push(view_expr);
        }
    }

    let view_body = if field_views.is_empty() {
        quote! {
            #waterui::component::stack::vstack(())
        }
    } else {
        quote! {
            let projected = <Self as #waterui::reactive::project::Project>::project(binding);

            #waterui::component::stack::vstack((
                #(#field_views,)*
            ))
        }
    };

    // The trailing comma inside the inner repetition matters: `#(T),*` over a
    // single field emits `(V)`, which is a parenthesized type rather than a
    // one-element tuple, so a single-field form would declare `VStack<(V,)>`
    // while `#view_body` builds `VStack<((V,),)>`. Spelling the repetition the
    // same way the body does keeps the two in step at every arity, including zero.
    Ok(quote! {
        impl #impl_generics #waterui::FormBuilder for #name #ty_generics #where_clause {
            type View<L: #waterui::component::label::LabelKind> =
                #waterui::component::stack::VStack<((#(#view_types,)*),)>;

            fn view<M, L: #waterui::component::IntoLabel<M>>(
                binding: &#waterui::Binding<Self>,
                _label: L,
            ) -> Self::View<L::Kind> {
                #view_body
            }
        }
    })
}

pub fn expand_attr(
    args: &TokenStream2,
    input: &DeriveInput,
    waterui: &TokenStream2,
) -> syn::Result<TokenStream2> {
    if !args.is_empty() {
        return Err(syn::Error::new(
            args.span(),
            "`#[form]` on a struct takes no arguments; place `#[form(...)]` options on individual fields",
        ));
    }

    match &input.data {
        Data::Struct(data_struct) => match &data_struct.fields {
            Fields::Named(_) => {}
            _ => {
                return Err(syn::Error::new_spanned(
                    input,
                    "The #[form] macro can only be applied to structs with named fields",
                ));
            }
        },
        _ => {
            return Err(syn::Error::new_spanned(
                input,
                "The #[form] macro can only be applied to structs",
            ));
        }
    }

    Ok(quote! {
        #[derive(Default, Clone, Debug, #waterui::FormBuilder, #waterui::Project)]
        #input
    })
}

/// Converts `snake_case` to "Title Case".
fn snake_to_title_case(s: &str) -> String {
    s.split('_')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first
                    .to_uppercase()
                    .chain(chars.as_str().to_lowercase().chars())
                    .collect()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::{expand_attr, expand_derive};
    use quote::quote;

    #[test]
    fn doc_comments_are_not_emitted_as_prompts() {
        let input: syn::DeriveInput = syn::parse_quote! {
            struct Profile {
                /// Internal doc comment that must never leak to UI
                full_name: String,
            }
        };
        let expanded = expand_derive(&input, &quote!(::waterui))
            .expect("derive should expand")
            .to_string();
        assert!(!expanded.contains("Internal doc comment"));
        assert!(!expanded.contains(". prompt"));
        assert!(expanded.contains("\"Full Name\""));
    }

    #[test]
    fn field_attributes_expand_to_explicit_modifiers_and_skip() {
        let input: syn::DeriveInput = syn::parse_quote! {
            struct Account {
                #[form(label = "Email Address", prompt = "you@example.com")]
                email: Str,
                #[form(secure, prompt = "At least 12 characters")]
                password: Str,
                #[form(range = 0..=100, step = 5)]
                age: i32,
                #[form(skip)]
                internal_id: u64,
            }
        };
        let expanded = expand_derive(&input, &quote!(::waterui))
            .expect("derive should expand")
            .to_string();
        assert!(expanded.contains("\"Email Address\""));
        assert!(expanded.contains(". prompt (\"you@example.com\")"));
        assert!(expanded.contains("SecureField :: new"));
        assert!(expanded.contains("SecureFormField"));
        assert!(expanded.contains(". prompt (\"At least 12 characters\")"));
        assert!(expanded.contains(". range (0 ..= 100)"));
        assert!(expanded.contains(". step (5)"));
        assert!(!expanded.contains("internal_id"));
    }

    #[test]
    fn all_skipped_fields_emit_empty_vstack_without_project() {
        let input: syn::DeriveInput = syn::parse_quote! {
            struct HiddenState {
                #[form(skip)]
                token: u64,
            }
        };
        let expanded = expand_derive(&input, &quote!(::waterui))
            .expect("derive should expand")
            .to_string();
        assert!(!expanded.contains("Project"));
        assert!(expanded.contains("vstack (())"));
    }

    #[test]
    fn rejects_invalid_field_attribute_combinations() {
        let cases: &[syn::DeriveInput] = &[
            syn::parse_quote! {
                struct A {
                    #[form(unknown = "x")]
                    name: String,
                }
            },
            syn::parse_quote! {
                struct B {
                    #[form(skip, label = "Hidden")]
                    id: u64,
                }
            },
            syn::parse_quote! {
                struct C {
                    #[form(secure, range = 0..=10)]
                    secret: Str,
                }
            },
            syn::parse_quote! {
                struct D {
                    #[form(label = "A", label = "B")]
                    name: String,
                }
            },
            syn::parse_quote! {
                struct E {
                    #[form()]
                    name: String,
                }
            },
            syn::parse_quote! {
                struct F {
                    #[form(secure = true)]
                    secret: Str,
                }
            },
        ];

        for input in cases {
            assert!(
                expand_derive(input, &quote!(::waterui)).is_err(),
                "expected error for {}",
                input.ident
            );
        }
    }

    #[test]
    fn struct_form_attr_rejects_arguments() {
        let input: syn::DeriveInput = syn::parse_quote! {
            struct Profile {
                name: String,
            }
        };
        assert!(expand_attr(&quote!(skip), &input, &quote!(::waterui)).is_err());
        assert!(expand_attr(&quote!(), &input, &quote!(::waterui)).is_ok());
    }
}
