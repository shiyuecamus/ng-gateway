//! Test-mode predicates can also reach a function through a macro expansion.

use ast::{AnyHasAttrs, Attr, CfgPredExpr, CfgPredicate, ClosureExpr, Fn, Item, Meta};
use ra_ap_hir::{db::HirDatabase, CfgAtom, CfgExpr, CfgOptions, Macro, ModuleDef, Semantics};
use ra_ap_syntax::{
    ast::{self, HasAttrs},
    AstNode, SyntaxNode,
};

pub(super) fn in_body(node: &SyntaxNode) -> bool {
    let range = node.text_range();
    node.ancestors().any(|ancestor| {
        if let Some(function) = Fn::cast(ancestor.clone()) {
            return function
                .body()
                .is_some_and(|body| body.syntax().text_range().contains_range(range))
                || function
                    .param_list()
                    .is_some_and(|params| params.syntax().text_range().contains_range(range));
        }
        if let Some(closure) = ClosureExpr::cast(ancestor) {
            return closure
                .body()
                .is_some_and(|body| body.syntax().text_range().contains_range(range))
                || closure
                    .param_list()
                    .is_some_and(|params| params.syntax().text_range().contains_range(range));
        }
        false
    })
}

fn predicate(value: Option<CfgPredicate>) -> bool {
    match value {
        Some(CfgPredicate::CfgAtom(atom)) => {
            atom.eq_token().is_none()
                && atom
                    .ident_token()
                    .is_some_and(|token| token.text() == "test")
        }
        Some(CfgPredicate::CfgComposite(composite)) => {
            composite.cfg_predicates().any(|part| predicate(Some(part)))
        }
        None => false,
    }
}

fn attribute(meta: Meta) -> bool {
    match meta {
        Meta::CfgMeta(cfg) => predicate(cfg.cfg_predicate()),
        Meta::CfgAttrMeta(cfg) => predicate(cfg.cfg_predicate()) || cfg.metas().any(attribute),
        _ => false,
    }
}

pub(super) fn is_switch(node: &SyntaxNode) -> bool {
    if let Some(attr) = Attr::cast(node.clone()).and_then(|attr| attr.meta()) {
        return attribute(attr);
    }
    CfgPredExpr::cast(node.clone()).is_some_and(|expr| predicate(expr.cfg_predicate()))
}

pub(super) fn first_party(db: &dyn HirDatabase, definition: Macro) -> bool {
    ModuleDef::from(definition)
        .module(db)
        .is_some_and(|module| module.krate(db).origin(db).is_local())
}

fn configured(meta: Meta, cfg: &CfgOptions, test: bool) -> Option<bool> {
    match meta {
        Meta::CfgMeta(cfg_meta) => selected(cfg_meta.cfg_predicate()?, cfg, test),
        Meta::CfgAttrMeta(cfg_attr) => {
            if selected(cfg_attr.cfg_predicate()?, cfg, test)? {
                for branch in cfg_attr.metas() {
                    if !configured(branch, cfg, test)? {
                        return Some(false);
                    }
                }
            }
            Some(true)
        }
        other if other.simple_name().as_deref() == Some("test") => Some(test),
        _ => Some(true),
    }
}

fn selected(predicate: CfgPredicate, cfg: &CfgOptions, test: bool) -> Option<bool> {
    CfgExpr::parse_from_ast(predicate).fold(&|atom| match atom {
        CfgAtom::Flag(name) if name.as_str() == "test" => test,
        other => cfg.check_atom(other),
    })
}

fn item_exists(site: &SyntaxNode, cfg: &CfgOptions, test: bool) -> bool {
    site.ancestors()
        .filter(|node| Item::can_cast(node.kind()))
        .filter_map(AnyHasAttrs::cast)
        .flat_map(|item| item.attrs())
        .filter_map(|attr| attr.meta())
        .all(|meta| configured(meta, cfg, test).unwrap_or(true))
}

pub(super) fn selects_definition<DB: HirDatabase>(
    semantic: &Semantics<'_, DB>,
    site: &SyntaxNode,
    definition: Macro,
) -> bool {
    let Some(scope) = semantic.scope(site) else {
        return false;
    };
    let cfg = scope.krate().cfg(semantic.db);
    // A local fixture may use a helper that only exists with the fixture. A caller present
    // in both modes must not silently select different implementations of the same macro.
    if item_exists(site, cfg, false) != item_exists(site, cfg, true) {
        return false;
    }
    semantic.source(definition).is_some_and(|source| {
        let node = source.value.syntax();
        item_exists(node, cfg, false) != item_exists(node, cfg, true)
    })
}
