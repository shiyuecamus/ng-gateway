//! Inventory authored test configuration inside executable Rust bodies.

use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
use syn::{
    parse::Parser, parse2, punctuated::Punctuated, spanned::Spanned, visit::Visit, Attribute,
    Block, ExprClosure, File, ImplItemFn, ItemFn, Macro, Meta, Signature, Token, TraitItemFn,
};

/// Find test predicates without evaluating any particular Cargo feature combination.
pub(super) fn inspect(file: &File) -> Vec<Span> {
    let mut inspector = Body {
        depth: 0,
        sites: Vec::new(),
    };
    inspector.visit_file(file);
    inspector.sites
}

struct Body {
    depth: usize,
    sites: Vec<Span>,
}

impl Body {
    /// Item attributes live outside its own execution body.
    fn function(&mut self, attributes: &[Attribute], signature: &Signature, block: Option<&Block>) {
        for attribute in attributes {
            self.visit_attribute(attribute);
        }
        self.depth += 1;
        self.visit_signature(signature);
        if let Some(block) = block {
            self.visit_block(block);
        }
        self.depth -= 1;
    }

    /// Inspect authored macro arguments, including the payload of a nested cfg! call.
    fn tokens(&mut self, tokens: TokenStream) {
        let parts = tokens.into_iter().collect::<Vec<_>>();
        for window in parts.windows(2) {
            let [TokenTree::Punct(prefix), TokenTree::Group(group)] = window else {
                continue;
            };
            if prefix.as_char() == '#' && group.delimiter() == Delimiter::Bracket {
                if let Ok(attribute) = parse2::<Meta>(group.stream()) {
                    if test_attribute(&attribute) {
                        self.sites.push(prefix.span());
                    }
                }
            }
        }
        for window in parts.windows(3) {
            let [TokenTree::Ident(name), TokenTree::Punct(bang), TokenTree::Group(group)] = window
            else {
                continue;
            };
            if name == "cfg" && bang.as_char() == '!' && test_predicate(group.stream()) {
                self.sites.push(name.span());
            }
        }
        for part in parts {
            if let TokenTree::Group(group) = part {
                self.tokens(group.stream());
            }
        }
    }
}

impl<'ast> Visit<'ast> for Body {
    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        self.function(&item.attrs, &item.sig, Some(&item.block));
    }

    fn visit_impl_item_fn(&mut self, item: &'ast ImplItemFn) {
        self.function(&item.attrs, &item.sig, Some(&item.block));
    }

    fn visit_trait_item_fn(&mut self, item: &'ast TraitItemFn) {
        self.function(&item.attrs, &item.sig, item.default.as_ref());
    }

    fn visit_expr_closure(&mut self, closure: &'ast ExprClosure) {
        for attribute in &closure.attrs {
            self.visit_attribute(attribute);
        }
        self.depth += 1;
        for input in &closure.inputs {
            self.visit_pat(input);
        }
        self.visit_expr(&closure.body);
        self.depth -= 1;
    }

    fn visit_attribute(&mut self, attribute: &'ast Attribute) {
        if self.depth > 0 && test_attribute(&attribute.meta) {
            self.sites.push(attribute.meta.span());
        }
    }

    fn visit_macro(&mut self, invocation: &'ast Macro) {
        if self.depth == 0 {
            return;
        }
        if invocation
            .path
            .segments
            .last()
            .is_some_and(|part| part.ident == "cfg")
            && test_predicate(invocation.tokens.clone())
        {
            self.sites.push(invocation.path.span());
        }
        self.tokens(invocation.tokens.clone());
    }
}

fn test_attribute(attribute: &Meta) -> bool {
    let Meta::List(list) = attribute else {
        return false;
    };
    if list.path.is_ident("cfg") {
        return test_predicate(list.tokens.clone());
    }
    list.path.is_ident("cfg_attr")
        && metas(list.tokens.clone()).is_some_and(|items| {
            let mut items = items.iter();
            items.next().is_some_and(test_meta) || items.any(test_attribute)
        })
}

fn test_predicate(tokens: TokenStream) -> bool {
    metas(tokens).is_some_and(|predicates| predicates.iter().any(test_meta))
}

fn metas(tokens: TokenStream) -> Option<Punctuated<Meta, Token![,]>> {
    let parser = Punctuated::<Meta, Token![,]>::parse_terminated;
    parser.parse2(tokens).ok()
}

fn test_meta(predicate: &Meta) -> bool {
    match predicate {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) => test_predicate(list.tokens.clone()),
        Meta::NameValue(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::inspect;
    use syn::{parse_file, Result};

    #[test]
    fn module_selection_and_non_test_predicates_preserve_the_body() -> Result<()> {
        let file = parse_file(
            r#"
            #[cfg(test)]
            mod tests { fn drive() { assert!(cfg!(unix)); } }
            #[cfg_attr(test, allow(dead_code))]
            fn live() { #[cfg(feature = "test")] let _feature = 0; }
            "#,
        )?;
        assert!(inspect(&file).is_empty());
        Ok(())
    }

    #[test]
    fn nested_test_predicates_are_found_in_methods_closures_and_macro_arguments() -> Result<()> {
        let file = parse_file(
            r#"
            struct Owner;
            impl Owner {
                fn run() {
                    #[cfg(not(test))] let _real = 1;
                    let _closure = || { #[cfg_attr(any(test, unix), inline)] call(); };
                    let _test = cfg!(all(test, unix));
                    select! { _ = receive() => { #[cfg(test)] inspect(); }, }
                }
            }
            trait Trait { fn run() { if cfg!(test) { inspect(); } } }
            fn conditional_parameter(#[cfg_attr(unix, cfg(test))] value: bool) {}
            "#,
        )?;
        assert_eq!(inspect(&file).len(), 6);
        Ok(())
    }

    #[test]
    fn match_arms_struct_fields_and_call_arguments_retain_their_own_locations() -> Result<()> {
        let file = parse_file(
            r#"
            fn run() {
                match select() {
                    #[cfg(not(test))] Live => accept(Holder {
                        #[cfg(test)] value: 1,
                    }),
                    _ => accept(#[cfg_attr(test, cfg(unix))] fallback()),
                }
                fn nested(#[cfg(any(test, unix))] value: usize) { examine(value); }
            }
            "#,
        )?;
        let lines = inspect(&file)
            .into_iter()
            .map(|site| site.start().line)
            .collect::<Vec<_>>();
        assert_eq!(lines, [4, 5, 7, 9]);
        Ok(())
    }
}
