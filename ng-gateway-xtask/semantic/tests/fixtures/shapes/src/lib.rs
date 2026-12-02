//! Expand a fixed safe diagnostic fixture.

use proc_macro::{Ident, Punct, Spacing, Span, TokenStream, TokenTree};

#[proc_macro]
pub fn emit_qualified_item(_: TokenStream) -> TokenStream {
    let item = [
        TokenTree::Ident(Ident::new("pub", Span::call_site())),
        TokenTree::Ident(Ident::new("struct", Span::call_site())),
        TokenTree::Ident(Ident::new("ProcGenerated", Span::call_site())),
        TokenTree::Punct(Punct::new(';', Spacing::Alone)),
    ];
    let mut stream = TokenStream::new();
    stream.extend(item);
    stream
}

#[proc_macro_attribute]
pub fn expose_attribute(_: TokenStream, mut item: TokenStream) -> TokenStream {
    let forwarding: TokenStream = "pub use crate::shadow::Anchor as AttributeForwarded;"
        .parse()
        .expect("fixture attribute expansion must contain valid tokens");
    item.extend(forwarding);
    item
}

#[proc_macro_derive(ExposeImport)]
pub fn derive_expose_import(_: TokenStream) -> TokenStream {
    "pub(crate) use crate::shadow::Anchor as DeriveForwarded;"
        .parse()
        .expect("fixture derive expansion must contain valid tokens")
}

#[proc_macro_derive(NoAdditionalItems)]
pub fn derive_without_items(_: TokenStream) -> TokenStream {
    TokenStream::new()
}

#[proc_macro_attribute]
pub fn replace_fixture(_: TokenStream, _: TokenStream) -> TokenStream {
    "pub use crate::shadow::Anchor as Replacement;"
        .parse()
        .expect("fixture replacement must contain valid tokens")
}
