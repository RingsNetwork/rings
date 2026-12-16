//! Procedural macros shared by Rings crates.
#![deny(clippy::missing_docs_in_private_items)]
#![cfg_attr(
    test,
    allow(clippy::allow_attributes, clippy::missing_docs_in_private_items)
)]

extern crate proc_macro;
use proc_macro::TokenStream;

/// Attach `wasm_bindgen` when compiling the annotated item for a `wasm` target family.
/// wasm_export does not work for Js Class. To export a class to js,
/// you should use wasm_bindgen or __wasm_bindgen_class_marker.
/// ref: <https://docs.rs/wasm-bindgen-macro/0.2.86/src/wasm_bindgen_macro/lib.rs.html#51>
#[proc_macro_attribute]
pub fn wasm_export(attr: TokenStream, input: TokenStream) -> TokenStream {
    if !attr.is_empty() {
        return syn::Error::new(
            proc_macro2::Span::call_site(),
            "wasm_export does not support attribute arguments",
        )
        .to_compile_error()
        .into();
    }
    let input: proc_macro2::TokenStream = input.into();
    quote::quote! {
        #[cfg_attr(target_family = "wasm", wasm_bindgen::prelude::wasm_bindgen)]
        #input
    }
    .into()
}
