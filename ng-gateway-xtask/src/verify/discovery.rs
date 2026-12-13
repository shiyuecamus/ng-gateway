//! Locate queries on syntax nodes instead of storing source fragments or byte offsets.
use crate::workspace_root;
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::Span;
use serde::Serialize;
use std::{fs, mem, path::PathBuf};
use syn::{
    spanned::Spanned,
    visit::{self, Visit},
    Expr, ExprCall, ExprMethodCall, ImplItemFn, ItemFn, ItemImpl, Macro, Path, Signature,
    TraitItemFn, Type, TypeReference,
};

#[derive(Serialize)]
struct Site {
    kind: &'static str,
    name: String,
    owner: String,
    start: usize,
    end: usize,
}

#[derive(Default)]
struct Scanner {
    owner: String,
    sites: Vec<Site>,
    prefix: usize,
}

impl Scanner {
    fn record(&mut self, kind: &'static str, name: String, span: Span) {
        let bytes = span.byte_range();
        self.sites.push(Site {
            kind,
            name,
            owner: self.owner.clone(),
            start: self.prefix + bytes.start,
            end: self.prefix + bytes.end,
        });
    }

    fn function(&mut self, sig: &Signature, span: Span) -> String {
        let old = mem::replace(&mut self.owner, sig.ident.to_string());
        self.record("body", self.owner.clone(), span);
        self.record("signature", self.owner.clone(), sig.span());
        old
    }
}

impl<'ast> Visit<'ast> for Scanner {
    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        let old = self.function(&item.sig, item.span());
        visit::visit_item_fn(self, item);
        self.owner = old;
    }

    fn visit_impl_item_fn(&mut self, item: &'ast ImplItemFn) {
        let old = self.function(&item.sig, item.span());
        visit::visit_impl_item_fn(self, item);
        self.owner = old;
    }

    fn visit_trait_item_fn(&mut self, item: &'ast TraitItemFn) {
        let old = self.function(&item.sig, item.span());
        visit::visit_trait_item_fn(self, item);
        self.owner = old;
    }

    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if let Expr::Path(function) = call.func.as_ref() {
            let name = function
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect::<Vec<_>>()
                .join("::");
            self.record("call", name, call.span());
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        self.record("method", call.method.to_string(), call.span());
        visit::visit_expr_method_call(self, call);
    }

    fn visit_macro(&mut self, invocation: &'ast Macro) {
        if let Some(name) = invocation.path.segments.last() {
            self.record("macro", name.ident.to_string(), name.ident.span());
            if invocation.path.segments.len() > 1 {
                let path = invocation
                    .path
                    .segments
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .collect::<Vec<_>>()
                    .join("::");
                self.record("macro", path, invocation.path.span());
            }
        }
        visit::visit_macro(self, invocation);
    }

    fn visit_item_impl(&mut self, item: &'ast ItemImpl) {
        if let Some((path, _)) = &item.trait_ {
            if let Some(segment) = path.segments.last() {
                self.record("impl", segment.ident.to_string(), item.span());
            }
        }
        visit::visit_item_impl(self, item);
    }

    fn visit_type_reference(&mut self, reference: &'ast TypeReference) {
        if let Type::Path(ty) = reference.elem.as_ref() {
            if let Some(seg) = ty.path.segments.last() {
                self.record("type", seg.ident.to_string(), reference.span());
            }
        }
        visit::visit_type_reference(self, reference);
    }

    fn visit_path(&mut self, path: &'ast Path) {
        if let Some(name) = path.segments.last() {
            self.record("path", name.ident.to_string(), path.span());
        }
        visit::visit_path(self, path);
    }
}

pub(super) fn inspect(files: &[PathBuf]) -> AnyhowResult<()> {
    let root = workspace_root()?;
    for file in files {
        let path = root.join(file);
        ensure!(
            file.is_relative() && path.canonicalize()? == path && path.starts_with(&root),
            "Invalid Rust path"
        );
        let source = fs::read_to_string(&path)?;
        let syntax =
            syn::parse_file(&source).with_context(|| format!("Parse {}", path.display()))?;
        let mut scanner = Scanner {
            prefix: usize::from(source.starts_with('\u{feff}')) * 3
                + syntax.shebang.as_ref().map_or(0, String::len),
            ..Scanner::default()
        };
        scanner.visit_file(&syntax);
        scanner.sites.sort_by_key(|site| (site.start, site.end));
        println!("{}", serde_json::to_string(&(file, scanner.sites))?);
    }
    Ok(())
}
