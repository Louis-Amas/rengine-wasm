use proc_macro::TokenStream;
use quote::quote;
use syn::parse_macro_input;

#[proc_macro_derive(ToIndicators, attributes(indicator))]
pub fn derive_to_indicators(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    let name = &input.ident;

    let mut prefix = String::new();
    for attr in &input.attrs {
        if attr.path().is_ident("indicator") {
            if let Err(err) = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("prefix") {
                    let content: syn::LitStr = meta.value()?.parse()?;
                    prefix = content.value();
                    Ok(())
                } else {
                    Err(meta.error("unsupported attribute"))
                }
            }) {
                return err.to_compile_error().into();
            }
        }
    }

    let fields = match input.data {
        syn::Data::Struct(ref data) => &data.fields,
        _ => {
            return syn::Error::new_spanned(input, "ToIndicators only supports structs")
                .to_compile_error()
                .into()
        }
    };

    let mut set_indicators = Vec::new();

    for field in fields {
        let field_name = &field.ident;
        let ty = &field.ty;

        // Check if type is Decimal. This is a heuristic.
        let is_decimal = if let syn::Type::Path(type_path) = ty {
            if let Some(segment) = type_path.path.segments.last() {
                segment.ident == "Decimal"
            } else {
                false
            }
        } else {
            false
        };

        if is_decimal {
            if let Some(ident) = field_name {
                let field_str = ident.to_string();
                set_indicators.push(quote! {
                    requests.push(rengine_types::ExecutionRequest::SetIndicator(format!("{}{}{}", #prefix, market_prefix, #field_str).into(), self.#ident));
                });
            }
        }
    }

    let expanded = quote! {
        impl #name {
            pub fn indicators(&self) -> Vec<rengine_types::ExecutionRequest> {
                self.indicators_with_market("")
            }

            pub fn indicators_with_market(&self, market: &str) -> Vec<rengine_types::ExecutionRequest> {
                let mut requests = Vec::new();
                let market_prefix = if market.is_empty() {
                    String::new()
                } else {
                    format!("{}_", market)
                };
                #(#set_indicators)*
                requests
            }
        }
    };

    TokenStream::from(expanded)
}

#[proc_macro_derive(FromIndicators, attributes(indicator))]
pub fn derive_from_indicators(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    let name = &input.ident;

    let mut prefix = String::new();
    for attr in &input.attrs {
        if attr.path().is_ident("indicator") {
            if let Err(err) = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("prefix") {
                    let content: syn::LitStr = meta.value()?.parse()?;
                    prefix = content.value();
                    Ok(())
                } else {
                    Err(meta.error("unsupported attribute"))
                }
            }) {
                return err.to_compile_error().into();
            }
        }
    }

    let fields = match input.data {
        syn::Data::Struct(ref data) => &data.fields,
        _ => {
            return syn::Error::new_spanned(input, "FromIndicators only supports structs")
                .to_compile_error()
                .into()
        }
    };

    let mut field_inits = Vec::new();

    for field in fields {
        let field_name = &field.ident;
        let ty = &field.ty;

        // Check if type is Decimal
        let is_decimal = if let syn::Type::Path(type_path) = ty {
            if let Some(segment) = type_path.path.segments.last() {
                segment.ident == "Decimal"
            } else {
                false
            }
        } else {
            false
        };

        if let Some(ident) = field_name {
            if is_decimal {
                let field_str = ident.to_string();
                field_inits.push(quote! {
                    #ident: strategy_api::get_indicator(&format!("{}{}{}", #prefix, market_prefix, #field_str)).unwrap_or(rust_decimal_macros::dec!(0))
                });
            } else {
                // For non-Decimal fields, use Default
                field_inits.push(quote! {
                    #ident: Default::default()
                });
            }
        }
    }

    let expanded = quote! {
        impl #name {
            pub fn from_indicators() -> Self {
                Self::from_indicators_with_market("")
            }

            pub fn from_indicators_with_market(market: &str) -> Self {
                let market_prefix = if market.is_empty() {
                    String::new()
                } else {
                    format!("{}_", market)
                };
                Self {
                    #(#field_inits),*
                }
            }
        }
    };

    TokenStream::from(expanded)
}
