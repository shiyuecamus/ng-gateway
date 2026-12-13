#![forbid(unsafe_code)]
mod auto_uuid;
mod seed;

use proc_macro::TokenStream;
use syn::{parse_macro_input, DeriveInput};

/// Derives SeedableInitializer trait implementation for structs
///
/// This macro automatically implements the SeedableInitializer trait for the target struct
#[proc_macro_derive(SeedableInitializer, attributes(seedable))]
pub fn derive_seedable_initializer(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match seed::expand_derive_seedable_initializer(input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// Derives UnseedableInitializer trait implementation for structs
///
/// This macro automatically implements the UnseedableInitializer trait for the target struct
#[proc_macro_derive(UnseedableInitializer, attributes(unseedable))]
pub fn derive_unseedable_initializer(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match seed::expand_derive_unseedable_initializer(input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// Automatically implements ActiveModelBehavior for sea-orm models
/// with UUID generation for the id field
///
/// This macro generates the boilerplate code for automatic UUID generation
/// during entity creation
#[proc_macro_derive(AutoUuid)]
pub fn auto_uuid(input: TokenStream) -> TokenStream {
    auto_uuid::auto_uuid(input)
}
