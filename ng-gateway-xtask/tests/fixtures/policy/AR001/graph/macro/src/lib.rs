use proc_macro::{Literal, TokenStream, TokenTree};

#[proc_macro]
pub fn version(_: TokenStream) -> TokenStream {
    TokenStream::from(TokenTree::Literal(Literal::u8_suffixed(fixture_runtime::VERSION)))
}
