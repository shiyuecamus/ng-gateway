use proc_macro::TokenStream;

#[proc_macro_attribute]
pub fn test_body(_: TokenStream, mut item: TokenStream) -> TokenStream {
    item.extend(tokens(
        "pub fn generated_attribute_body() -> u8 { if cfg!(test) { 2 } else { 1 } }",
    ));
    item
}

#[proc_macro_derive(TestBody)]
pub fn derive_test_body(_: TokenStream) -> TokenStream {
    tokens("impl Derived { pub fn generated_derive_body() -> u8 { let value = || if cfg!(test) { 4 } else { 3 }; value() } }")
}

#[proc_macro_attribute]
pub fn independent_tests(_: TokenStream, mut item: TokenStream) -> TokenStream {
    item.extend(tokens(
        "#[cfg(test)] mod generated_tests { #[test] fn separate_module_is_allowed() {} }",
    ));
    item
}

fn tokens(source: &str) -> TokenStream {
    source.parse().expect("constant macro fixture tokens")
}
