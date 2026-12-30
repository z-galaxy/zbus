//! The macros of the wire format.
//!
//! zbus_utils expands them, as it does those of zgvariant.

use std::str::FromStr;

use proc_macro2::{Span, TokenStream};
use syn::{DeriveInput, Error, LitStr, spanned::Spanned};
use zbus_utils::{
    derive::{Config, StructAttributes, expand_signature_macro},
    signature::{self, Signature},
};

use crate::utils;

/// Expand a derive macro with `expand`.
///
/// A type that only GVariant has is an error in its `signature` attribute.
pub fn expand_derive<F>(input: TokenStream, expand: F) -> Result<TokenStream, Error>
where
    F: FnOnce(DeriveInput, &Config) -> Result<TokenStream, Error>,
{
    let input: DeriveInput = syn::parse2(input)?;
    let config = utils::derive_config();
    let attributes = StructAttributes::parse_with_lists(&input.attrs, config.attr_lists)?;
    if let Some(signature) = &attributes.signature {
        reject_gvariant_types(signature, input.span())?;
    }

    expand(input, &config)
}

/// Expand the `signature` macro.
///
/// A type that only GVariant has is an error.
pub fn expand_signature(input: TokenStream) -> Result<TokenStream, Error> {
    let signature: LitStr = syn::parse2(input.clone())?;
    reject_gvariant_types(&signature.value(), signature.span())?;

    expand_signature_macro(input, &utils::wire_path())
}

/// Fail if a type that only GVariant has is in `signature`.
///
/// The parser of signatures accepts such types if zgvariant's macros are part of the same build, as
/// they enable the `gvariant` feature of zbus_utils. The expansion of a macro reports any other
/// problem with its signature.
fn reject_gvariant_types(signature: &str, span: Span) -> Result<(), Error> {
    match Signature::from_str(signature) {
        Ok(signature) if signature.contains_gvariant_type() => {
            Err(Error::new(span, signature::Error::InvalidSignature))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use quote::quote;
    use zbus_utils::derive::{
        expand_deserialize_dict_derive, expand_serialize_dict_derive, expand_type_derive,
    };

    use super::*;

    /// No feature of zbus_utils makes these signatures valid here.
    #[test]
    fn gvariant_types() {
        for signature in ["mi", "ami", "()", "a()"] {
            expand_signature(quote! { #signature }).unwrap_err();
            expand_derive(foo(signature), expand_type_derive).unwrap_err();
        }
        for signature in ["a{smi}", "a{s()}"] {
            expand_derive(foo(signature), expand_serialize_dict_derive).unwrap_err();
            expand_derive(foo(signature), expand_deserialize_dict_derive).unwrap_err();
        }
    }

    fn foo(signature: &str) -> TokenStream {
        quote! {
            #[zbus(signature = #signature)]
            struct Foo {
                field: u8,
            }
        }
    }
}
