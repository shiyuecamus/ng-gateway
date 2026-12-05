//! Resolve real expansions and preserve their definition and invocation locations.

use crate::{
    import_origins::glob_leaves, native_macro_blocks::UnsafeBlock, Definition, SourceSpan, Span,
};
use anyhow::{bail, ensure, Context, Result as AnyhowResult};
use ast::{Attr, BlockExpr, Item, MacroCall, Meta, Module, Path, Use};
use ra_ap_hir::{db::HirDatabase, HasSource, Macro, ModuleDef, PathResolution, Semantics};
use ra_ap_syntax::{
    ast::{self, HasAttrs, HasName, HasVisibility},
    AstNode, SyntaxNode, WalkEvent,
};
use ra_ap_vfs::Vfs;
use serde::Serialize;
use std::collections::{HashSet, VecDeque};

/// A caller-selected expansion root anchored to compiled syntax.
pub(super) enum Input {
    Bang(MacroCall),
    Attribute(Item),
    Derive(Meta),
    EmittedDerive {
        attribute: Attr,
        slot: usize,
        definition: Macro,
        output: SyntaxNode,
    },
}

/// One actual expansion and its definition owner.
#[derive(Serialize)]
pub(super) struct MacroExpansion {
    parent_expansion: Option<usize>,
    invocation: Span,
    #[serde(skip_serializing_if = "Option::is_none")]
    derive_slot: Option<usize>,
    #[serde(flatten)]
    definition: Definition,
    definition_source: Option<SourceSpan>,
    output_bytes: u32,
    imports: Vec<ExpandedImport>,
    absolute_roots: Vec<AbsoluteRoot>,
    module_layout: ExpandedModuleLayout,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_unsafe_blocks: Option<Vec<UnsafeBlock>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_template_output: Option<String>,
}

/// Syntax observations from this successful expansion branch.
/// Active file ownership still comes from the compiled crate module graph.
#[derive(Default, Serialize)]
struct ExpandedModuleLayout {
    external_declarations: Vec<LayoutSite>,
    include_candidates: Vec<LayoutSite>,
    unexpanded_derives: Vec<LayoutSite>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    emitted_derives: Vec<EmittedDerive>,
}

/// Keep the outcomes ordered by the compiler's derive slots for one emitted attribute.
#[derive(Serialize)]
struct EmittedDerive {
    span: Span,
    outcomes: Vec<DeriveOutcome>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum DeriveOutcome {
    ExpandedCustom {
        slot: usize,
    },
    BuiltinWithoutSyntax {
        slot: usize,
        name: String,
        crate_root: String,
    },
    Unsupported {
        slot: Option<usize>,
        reason: &'static str,
    },
}

/// One potential source/module edge anchored to expansion coordinates.
#[derive(Serialize)]
struct LayoutSite {
    name: String,
    span: Span,
    origin: Option<SourceSpan>,
}

impl LayoutSite {
    fn new<DB: HirDatabase>(
        name: String,
        node: &SyntaxNode,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> Self {
        Self {
            name,
            span: node.text_range().into(),
            origin: authored_span(node, semantic, vfs),
        }
    }
}

/// A forwarding, block-scoped, or glob import emitted by the macro engine.
#[derive(Serialize)]
struct ExpandedImport {
    visibility: Option<String>,
    block_scoped: bool,
    span: Span,
    origin: Option<SourceSpan>,
    globs: Vec<ExpandedGlob>,
}

#[derive(Serialize)]
struct ExpandedGlob {
    span: Span,
    leaf_origin: Option<SourceSpan>,
}

#[derive(Serialize)]
struct AbsoluteRoot {
    dependency_name: String,
    span: Span,
    owner: Option<Definition>,
    origin: Option<SourceSpan>,
}

impl MacroExpansion {
    pub(super) fn inspect<DB: HirDatabase>(
        first: Input,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
        nested_derives: bool,
        inspect_native_blocks: bool,
    ) -> AnyhowResult<Vec<Self>> {
        let mut outputs: Vec<Self> = Vec::new();
        let mut examined = HashSet::new();
        let mut pending = VecDeque::from([(first, None, false)]);
        let database = semantic.db;
        while let Some((input, parent_expansion, inherited_block)) = pending.pop_front() {
            let invocation: Span = input.syntax().text_range().into();
            let in_block = inherited_block || block_ancestor(input.syntax());
            let derive_slot = match &input {
                Input::EmittedDerive { slot, .. } => Some(*slot),
                _ => None,
            };
            let expanded = input.expand(semantic).with_context(|| {
                let parent = parent_expansion
                    .map(|index: usize| outputs[index].definition.definition.as_str());
                format!(
                    "Expand {} at bytes {}..{} in {}",
                    input.label(),
                    invocation.start,
                    invocation.end,
                    parent.unwrap_or("authored source")
                )
            })?;
            for (definition, root) in expanded {
                ensure!(
                    examined.insert(semantic.hir_file_for(&root)),
                    "Macro expansion graph revisited an invocation"
                );
                let definition_source = definition
                    .source_with_range(database)
                    .filter(|source| !source.file_id.is_macro())
                    .map(|source| SourceSpan {
                        path: vfs
                            .file_path(
                                source
                                    .file_id
                                    .original_file_respecting_includes(database)
                                    .file_id(database),
                            )
                            .to_string(),
                        span: source.value.0.into(),
                    });
                let mut imports = Vec::new();
                let mut absolute_roots = Vec::new();
                let mut module_layout = ExpandedModuleLayout::default();
                let mut native_unsafe_blocks = inspect_native_blocks.then(Vec::new);
                let mut nodes = root.preorder();
                while let Some(event) = nodes.next() {
                    let WalkEvent::Enter(node) = event else {
                        continue;
                    };
                    if let Some(item) = Item::cast(node.clone()) {
                        if semantic.resolve_attr_macro_call(&item).is_some() {
                            for attribute in item.attrs() {
                                if let Some(path) = attribute.path() {
                                    let first =
                                        path.segments().next().map(|segment| segment.parent_path());
                                    if let Some(candidate) = first {
                                        if let Some(dependency) =
                                            absolute_root(candidate, semantic, vfs)?
                                        {
                                            absolute_roots.push(dependency);
                                        }
                                    }
                                }
                            }
                            pending.push_back((
                                Input::Attribute(item),
                                Some(outputs.len()),
                                in_block,
                            ));
                            // An active attribute can replace the entire item. Inspect its
                            // compiled output before resolving any macro inside that item.
                            nodes.skip_subtree();
                            continue;
                        }
                        for attribute in item.attrs() {
                            let direct =
                                attribute.simple_name().is_some_and(|name| name == "derive");
                            let observation = nested_derives
                                .then(|| {
                                    emitted_derive(&attribute, direct, semantic, vfs, |input| {
                                        pending.push_back((input, Some(outputs.len()), in_block));
                                    })
                                })
                                .flatten();
                            let unresolved = observation.as_ref().is_some_and(|attribute| {
                                attribute.outcomes.iter().any(|outcome| {
                                    !matches!(outcome, DeriveOutcome::ExpandedCustom { .. })
                                })
                            });
                            if direct && !nested_derives || unresolved {
                                module_layout.unexpanded_derives.push(LayoutSite::new(
                                    "derive".into(),
                                    attribute.syntax(),
                                    semantic,
                                    vfs,
                                ));
                            }
                            module_layout.emitted_derives.extend(observation);
                        }
                    }
                    if let Some(blocks) = &mut native_unsafe_blocks {
                        blocks.extend(UnsafeBlock::inspect(
                            &node,
                            definition_source.as_ref(),
                            semantic,
                            vfs,
                        ));
                    }
                    if let Some(module) = Module::cast(node.clone()) {
                        if module.item_list().is_none() {
                            let name = module.name().context("Expanded file module has no name")?;
                            module_layout.external_declarations.push(LayoutSite::new(
                                name.text().to_string(),
                                module.syntax(),
                                semantic,
                                vfs,
                            ));
                        }
                    }
                    if let Some(nested) = MacroCall::cast(node.clone()) {
                        if nested
                            .path()
                            .and_then(|path| path.segment())
                            .and_then(|segment| segment.name_ref())
                            .is_some_and(|name| name.text() == "include")
                        {
                            // A rendered name is a candidate. Its next queued result supplies the owner.
                            module_layout.include_candidates.push(LayoutSite::new(
                                "include".into(),
                                nested.syntax(),
                                semantic,
                                vfs,
                            ));
                        }
                        pending.push_back((Input::Bang(nested), Some(outputs.len()), in_block));
                    }
                    if let Some(path) = Path::cast(node.clone()) {
                        if let Some(dependency) = absolute_root(path, semantic, vfs)? {
                            absolute_roots.push(dependency);
                        }
                    }
                    let Some(import) = Use::cast(node) else {
                        continue;
                    };
                    let visibility = import
                        .visibility()
                        .map(|item| item.syntax().text().to_string());
                    let block_scoped = in_block || block_ancestor(import.syntax());
                    let globs = glob_leaves(&import)?;
                    if visibility.is_none() && !block_scoped && globs.is_empty() {
                        continue;
                    }
                    imports.push(ExpandedImport {
                        visibility,
                        block_scoped,
                        span: import.syntax().text_range().into(),
                        origin: authored_span(import.syntax(), semantic, vfs),
                        globs: globs
                            .into_iter()
                            .map(|(leaf, star)| ExpandedGlob {
                                span: star.text_range().into(),
                                leaf_origin: authored_span(leaf.syntax(), semantic, vfs),
                            })
                            .collect(),
                    });
                }
                let native_template_output = (u32::from(root.text_range().len()) <= 512
                    && native_unsafe_blocks
                        .as_ref()
                        .is_some_and(|blocks| blocks.iter().any(UnsafeBlock::has_template_call)))
                .then(|| root.text().to_string());
                outputs.push(Self {
                    parent_expansion,
                    invocation,
                    derive_slot,
                    definition: Definition::resolve(ModuleDef::Macro(definition), database, vfs)?,
                    definition_source,
                    output_bytes: root.text_range().len().into(),
                    imports,
                    absolute_roots,
                    module_layout,
                    native_unsafe_blocks,
                    native_template_output,
                });
            }
        }
        Ok(outputs)
    }
}

impl Input {
    fn syntax(&self) -> &SyntaxNode {
        match self {
            Self::Bang(call) => call.syntax(),
            Self::Attribute(item) => item.syntax(),
            Self::Derive(meta) => meta.syntax(),
            Self::EmittedDerive { attribute, .. } => attribute.syntax(),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Bang(call) => call
                .path()
                .map(|path| path.syntax().text().to_string())
                .unwrap_or_else(|| "bang macro".into()),
            Self::Attribute(_) => "active attribute macro".into(),
            Self::Derive(_) | Self::EmittedDerive { .. } => "derive attribute".into(),
        }
    }

    fn expand<DB: HirDatabase>(
        &self,
        semantic: &Semantics<'_, DB>,
    ) -> AnyhowResult<Vec<(Macro, SyntaxNode)>> {
        match self {
            Self::Bang(call) => {
                let invocation = semantic
                    .to_def(call)
                    .context("Unresolved macro invocation")?;
                let definition = semantic
                    .resolve_macro_call(call)
                    .context("No definition owner for macro invocation")?;
                let expanded = semantic.expand(invocation);
                if let Some(error) = expanded.err {
                    bail!("Macro expansion failed: {error:?}");
                }
                Ok(vec![(definition, expanded.value)])
            }
            Self::Attribute(item) => {
                let definition = semantic
                    .resolve_attr_macro_call(item)
                    .context("No active procedural attribute on the requested item")?;
                let expanded = semantic
                    .expand_attr_macro(item)
                    .context("No syntax expansion for the active attribute")?;
                if let Some(error) = expanded.err {
                    bail!("Attribute expansion failed: {error:?}");
                }
                Ok(vec![(definition, expanded.value.value)])
            }
            Self::EmittedDerive {
                definition, output, ..
            } => Ok(vec![(*definition, output.clone())]),
            Self::Derive(meta) => {
                let definitions = semantic
                    .resolve_derive_macro(meta)
                    .context("Rust did not identify a derive attribute")?;
                let outputs = semantic
                    .expand_derive_macro(meta)
                    .context("No derive expansion results")?;
                ensure!(
                    !definitions.is_empty() && definitions.len() == outputs.len(),
                    "Derive expansion count differs from resolved definitions"
                );
                definitions
                    .into_iter()
                    .zip(outputs)
                    .map(|(definition, output)| {
                        let definition = definition.context("Unresolved derive macro")?;
                        let output = output.context("No syntax output for the selected derive")?;
                        if let Some(error) = output.err {
                            bail!("Derive expansion failed: {error:?}");
                        }
                        Ok((definition, output.value))
                    })
                    .collect()
            }
        }
    }
}

/// Only a compiled custom derive with a successful syntax expansion supplies a child branch.
fn emitted_derive<DB: HirDatabase>(
    attribute: &Attr,
    direct: bool,
    semantic: &Semantics<'_, DB>,
    vfs: &Vfs,
    mut queue: impl FnMut(Input),
) -> Option<EmittedDerive> {
    let span = attribute.syntax().text_range().into();
    let unsupported = |reason| EmittedDerive {
        span,
        outcomes: vec![DeriveOutcome::Unsupported { slot: None, reason }],
    };
    if !direct {
        return attribute
            .skip_cfg_attrs()
            .iter()
            .any(|meta| meta.simple_name().is_some_and(|name| name == "derive"))
            .then(|| unsupported("conditional_derive"));
    }
    let Some(meta) = attribute.meta() else {
        return Some(unsupported("missing_attribute_meta"));
    };
    let (Some(definitions), Some(outputs)) = (
        semantic.resolve_derive_macro(&meta),
        semantic.expand_derive_macro(&meta),
    ) else {
        return Some(unsupported("unavailable_compiled_attribute"));
    };
    if definitions.is_empty() || definitions.len() != outputs.len() {
        return Some(unsupported("unpaired_compiler_slots"));
    }
    let database = semantic.db;
    let outcomes = definitions
        .into_iter()
        .zip(outputs)
        .enumerate()
        .map(|(slot, (definition, output))| {
            let unavailable = |reason| DeriveOutcome::Unsupported {
                slot: Some(slot),
                reason,
            };
            let Some(definition) = definition else {
                return unavailable("unresolved_definition");
            };
            if definition.builtin_derive_kind(database).is_some() {
                if output.is_some() {
                    return unavailable("unexpected_builtin_output");
                }
                let krate = definition.module(database).krate(database);
                return DeriveOutcome::BuiltinWithoutSyntax {
                    slot,
                    name: definition
                        .name(database)
                        .display(database, krate.edition(database))
                        .to_string(),
                    crate_root: vfs.file_path(krate.root_file(database)).to_string(),
                };
            }
            if !definition.is_proc_macro() || !definition.is_derive(database) {
                return unavailable("unsupported_macro_kind");
            }
            let Some(output) = output else {
                return unavailable("missing_custom_output");
            };
            if output.err.is_some() {
                return unavailable("custom_expansion_error");
            }
            queue(Input::EmittedDerive {
                attribute: attribute.clone(),
                slot,
                definition,
                output: output.value,
            });
            DeriveOutcome::ExpandedCustom { slot }
        })
        .collect();
    Some(EmittedDerive { span, outcomes })
}

fn block_ancestor(node: &SyntaxNode) -> bool {
    node.ancestors()
        .any(|parent| BlockExpr::can_cast(parent.kind()))
}

fn absolute_root<DB: HirDatabase>(
    path: Path,
    semantic: &Semantics<'_, DB>,
    vfs: &Vfs,
) -> AnyhowResult<Option<AbsoluteRoot>> {
    if path.qualifier().is_some() {
        return Ok(None);
    }
    let Some(segment) = path.segment() else {
        return Ok(None);
    };
    let Some(name) = segment.name_ref() else {
        return Ok(None);
    };
    let absolute = path
        .coloncolon_token()
        .or_else(|| segment.coloncolon_token())
        .is_some_and(|token| token.text_range().end() <= name.syntax().text_range().start());
    if !absolute {
        return Ok(None);
    }
    let owner = match semantic.resolve_path(&path) {
        Some(PathResolution::Def(definition)) => {
            Some(Definition::resolve(definition, semantic.db, vfs)?)
        }
        _ => None,
    };
    Ok(Some(AbsoluteRoot {
        dependency_name: name.text().to_string(),
        span: name.syntax().text_range().into(),
        owner,
        origin: authored_span(name.syntax(), semantic, vfs),
    }))
}

fn authored_span<DB: HirDatabase>(
    node: &SyntaxNode,
    semantic: &Semantics<'_, DB>,
    vfs: &Vfs,
) -> Option<SourceSpan> {
    semantic
        .original_range_opt(node)
        .map(|location| SourceSpan {
            path: vfs
                .file_path(location.file_id.file_id(semantic.db))
                .to_string(),
            span: location.range.into(),
        })
}
