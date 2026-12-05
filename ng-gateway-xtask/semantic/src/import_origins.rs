//! Inventory authored glob imports using the active modules and lexical cfg.

use crate::{ModuleContext, Span};
use anyhow::{ensure, Context, Result as AnyhowResult};
use ast::{AnyHasAttrs, BlockExpr, CfgPredicate, Meta, Module as AstModule, Use, UseTree};
use ra_ap_hir::{db::HirDatabase, CfgAtom, CfgExpr, CfgOptions, Module, Semantics};
use ra_ap_syntax::{
    ast::{self, HasAttrs, HasName},
    AstNode, SyntaxToken,
};
use ra_ap_vfs::{FileId, Vfs};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct ModuleGlobs {
    #[serde(flatten)]
    context: ModuleContext,
    globs: Vec<Glob>,
}

#[derive(Serialize)]
struct Glob {
    span: Span,
    inline_modules: Vec<String>,
    inside_block: bool,
}

/// Report the same physical tokens independently for each reachable Cargo module.
pub(super) fn authored_globs<DB: HirDatabase>(
    semantic: &Semantics<'_, DB>,
    vfs: &Vfs,
    file: FileId,
    modules: &[Module],
) -> AnyhowResult<Vec<ModuleGlobs>> {
    let mut contexts = Vec::with_capacity(modules.len());
    for &module in modules {
        let source = semantic.module_definition_node(module);
        ensure!(
            source
                .file_id
                .file_id()
                .is_some_and(|actual| actual.file_id(semantic.db) == file),
            "Module glob inventory requires coordinates in the requested authored file"
        );
        let cfg = module.krate(semantic.db).cfg(semantic.db);
        let mut globs = Vec::new();
        for import in source.value.descendants().filter_map(Use::cast) {
            let tokens = glob_leaves(&import)?;
            if tokens.is_empty() {
                continue;
            }
            let mut inline_modules = Vec::new();
            let mut inside_block = false;
            let mut enabled = true;
            for ancestor in import.syntax().ancestors() {
                if let Some(owner) = AnyHasAttrs::cast(ancestor.clone()) {
                    for attribute in owner.attrs() {
                        let meta = attribute
                            .meta()
                            .context("Missing authored attribute syntax")?;
                        enabled &= is_configured(meta, cfg)?;
                    }
                }
                if ancestor == source.value {
                    break;
                }
                inside_block |= BlockExpr::can_cast(ancestor.kind());
                if let Some(inline) = AstModule::cast(ancestor) {
                    let name = inline.name().context("Missing inline module name")?;
                    inline_modules.push(name.text().to_string());
                }
            }
            if enabled {
                inline_modules.reverse();
                globs.extend(tokens.into_iter().map(|(_, star)| Glob {
                    span: star.text_range().into(),
                    inline_modules: inline_modules.clone(),
                    inside_block,
                }));
            }
        }
        globs.sort_unstable_by_key(|glob| (glob.span.start, glob.span.end));
        contexts.push(ModuleGlobs {
            context: ModuleContext::from_module(module, semantic.db, vfs),
            globs,
        });
    }
    contexts.sort_unstable_by(|left, right| left.context.cmp(&right.context));
    ensure!(
        contexts
            .windows(2)
            .all(|pair| pair[0].context != pair[1].context),
        "Semantic output cannot distinguish two Cargo glob contexts"
    );
    Ok(contexts)
}

/// Retain each glob leaf and its precise star token for source or expansion attribution.
pub(super) fn glob_leaves(import: &Use) -> AnyhowResult<Vec<(UseTree, SyntaxToken)>> {
    let tree = import.use_tree().context("Missing use tree")?;
    Ok(tree
        .syntax()
        .descendants()
        .filter_map(UseTree::cast)
        .filter_map(|tree| tree.star_token().map(|star| (tree, star)))
        .collect())
}

pub(super) fn is_configured(meta: Meta, cfg: &CfgOptions) -> AnyhowResult<bool> {
    match meta {
        Meta::CfgMeta(attribute) => predicate_enabled(attribute.cfg_predicate(), cfg),
        Meta::CfgAttrMeta(attribute) => {
            if predicate_enabled(attribute.cfg_predicate(), cfg)? {
                for branch in attribute.metas() {
                    if !is_configured(branch, cfg)? {
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        }
        other if other.simple_name().as_deref() == Some("test") => Ok(cfg
            .get_cfg_keys()
            .find(|key| key.as_str() == "test")
            .is_some_and(|key| cfg.check_atom(&CfgAtom::Flag(key.clone())))),
        _ => Ok(true),
    }
}

fn predicate_enabled(predicate: Option<CfgPredicate>, cfg: &CfgOptions) -> AnyhowResult<bool> {
    let predicate = CfgExpr::parse_from_ast(predicate.context("Missing cfg predicate")?);
    cfg.check(&predicate)
        .context("Cannot evaluate authored cfg predicate")
}
