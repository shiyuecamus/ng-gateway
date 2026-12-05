//! Resolve authored Rust paths using the active Cargo module and namespace.

use crate::{body_test_macros, import_origins::is_configured, Definition, ModuleContext, Span};
use anyhow::{ensure, Context, Result as AnyhowResult};
use ra_ap_hir::{
    db::HirDatabase, AsAssocItem, CfgOptions, ItemInNs, Module, ModuleDef, Name, PathResolution,
    Semantics,
};
use ra_ap_syntax::{
    ast::{
        AnyHasAttrs, Attr, HasAttrs, HasGenericArgs, HasName, Item, MacroCall, Meta,
        Module as SyntaxModule, NameRef, Path as SyntaxPath, PathSegment, PathType, RecordExpr,
        RecordPat, UseTree, Visibility,
    },
    AstNode, SyntaxNode, SyntaxToken, TextRange,
};
use ra_ap_vfs::{FileId, Vfs};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Serialize)]
pub(super) struct CrateUseSites {
    #[serde(flatten)]
    context: ModuleContext,
    modules: Vec<ModuleSites>,
}

#[derive(Serialize)]
struct ModuleSites {
    file: String,
    segments: Vec<String>,
    inspected_paths: usize,
    findings: Vec<Finding>,
}

#[derive(Serialize)]
struct Finding {
    span: Span,
    rule: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    definition: Option<Definition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_name: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    import: Option<ImportAdvice>,
}

#[derive(Serialize)]
struct ImportAdvice {
    /// The qualifier through the nominal name, excluding its generic arguments.
    replace: Span,
    path: String,
    module: Vec<String>,
    declaration: Definition,
}

pub(super) fn inspect<DB: HirDatabase>(
    roots: &[Module],
    semantic: &Semantics<'_, DB>,
    vfs: &Vfs,
) -> AnyhowResult<Vec<CrateUseSites>> {
    let db = semantic.db;
    let base = roots.iter().filter(|root| root.is_crate_root(db)).copied();
    let mut reports = Vec::new();
    for root in base {
        let krate = root.krate(db);
        let context = ModuleContext::from_module(root, db, vfs);
        let mut modules = Vec::new();
        for module in krate.modules(db) {
            let source = semantic.module_definition_node(module);
            let Some(file) = source.file_id.file_id() else {
                continue;
            };
            let file = file.file_id(db);
            if module.is_inline(db) {
                // Only physical files get their own traversal. Inline scopes use the nearest
                // compiled lexical module for resolution during the file traversal.
                continue;
            }
            let mut sites = Inspection {
                module,
                file,
                semantic,
                vfs,
                cfg: krate.cfg(db),
                error_aliases: error_alias_spellings(&source.value),
                inspected_paths: 0,
                findings: Vec::new(),
                seen: BTreeSet::new(),
            };
            sites.nodes(&source.value, None)?;
            let module_context = ModuleContext::from_module(module, db, vfs);
            sites
                .findings
                .sort_unstable_by_key(|finding| (finding.span.start, finding.rule));
            modules.push(ModuleSites {
                file: vfs.file_path(file).to_string(),
                segments: module_context.segments,
                inspected_paths: sites.inspected_paths,
                findings: sites.findings,
            });
        }
        modules.sort_unstable_by(|a, b| (&a.file, &a.segments).cmp(&(&b.file, &b.segments)));
        reports.push(CrateUseSites { context, modules });
    }
    ensure!(
        !reports.is_empty(),
        "Rust use-site inspection requires a Cargo target root"
    );
    reports.sort_unstable_by(|a, b| a.context.cmp(&b.context));
    Ok(reports)
}

struct Inspection<'a, 'db, DB: HirDatabase> {
    module: Module,
    file: FileId,
    semantic: &'a Semantics<'db, DB>,
    vfs: &'a Vfs,
    cfg: &'db CfgOptions,
    error_aliases: BTreeSet<String>,
    inspected_paths: usize,
    findings: Vec<Finding>,
    seen: BTreeSet<(u32, u32, &'static str)>,
}

struct Expansion<'a> {
    caller: TextRange,
    source: &'a SyntaxNode,
    depth: usize,
    in_body: bool,
    first_party: bool,
}

impl<'a> Expansion<'a> {
    fn at(
        site: &SyntaxNode,
        root: &'a SyntaxNode,
        parent: Option<&Self>,
        local: bool,
    ) -> Option<Self> {
        let depth = parent.map_or(1, |expansion| expansion.depth + 1);
        if depth > 32 {
            return None;
        }
        let (caller, source) = parent.map_or((site.text_range(), root), |expansion| {
            (expansion.caller, expansion.source)
        });
        Some(Self {
            caller,
            source,
            depth,
            in_body: parent.is_some_and(|expansion| expansion.in_body)
                || body_test_macros::in_body(site),
            first_party: local || parent.is_some_and(|expansion| expansion.first_party),
        })
    }
}

impl<'db, DB: HirDatabase> Inspection<'_, 'db, DB> {
    fn nodes(&mut self, root: &SyntaxNode, expansion: Option<&Expansion<'_>>) -> AnyhowResult<()> {
        for node in root.descendants() {
            if let Some(expansion) = expansion {
                if expansion.first_party
                    && (expansion.in_body || body_test_macros::in_body(&node))
                    && body_test_macros::is_switch(&node)
                {
                    self.record(
                        expansion.caller,
                        "expanded_test_configuration",
                        None,
                        None,
                        None,
                    )?;
                }
            }
            if let Some(path) = SyntaxPath::cast(node.clone()) {
                if path.parent_path().is_none()
                    && !path.syntax().ancestors().any(|parent| {
                        Attr::can_cast(parent.kind())
                            || UseTree::can_cast(parent.kind())
                            || Visibility::can_cast(parent.kind())
                    })
                    && self.active(&node, root)?
                {
                    self.path(&path, expansion)?;
                }
            } else if let Some(tree) = UseTree::cast(node.clone()) {
                if expansion.is_none()
                    && tree.use_tree_list().is_none()
                    && self.active(&node, root)?
                {
                    self.binding(&tree)?;
                }
            } else if let Some(call) = MacroCall::cast(node.clone()) {
                if self.active(&node, root)? {
                    self.expansion(&call, root, expansion)?;
                }
            } else if let Some(attribute) = Attr::cast(node.clone()) {
                if let Some(meta) = attribute.meta() {
                    if meta.simple_name().as_deref() == Some("derive")
                        && self.active(&node, root)?
                    {
                        self.derive_expansions(&meta, &node, root, expansion)?;
                    }
                }
            } else if let Some(item) = Item::cast(node.clone()) {
                if item.attrs().next().is_some() && self.active(&node, root)? {
                    self.attribute_expansion(&item, root, expansion)?;
                }
            }
        }
        Ok(())
    }

    fn active(&self, node: &SyntaxNode, root: &SyntaxNode) -> AnyhowResult<bool> {
        for ancestor in node.ancestors() {
            if let Some(owner) = AnyHasAttrs::cast(ancestor.clone()) {
                for attribute in owner.attrs() {
                    let meta = attribute
                        .meta()
                        .context("Missing authored attribute syntax")?;
                    if !is_configured(meta, self.cfg)? {
                        return Ok(false);
                    }
                }
            }
            if ancestor == *root {
                break;
            }
        }
        Ok(true)
    }

    fn path(&mut self, path: &SyntaxPath, expansion: Option<&Expansion<'_>>) -> AnyhowResult<()> {
        let Some(last) = path.segment() else {
            return Ok(());
        };
        let spelling = last.name_ref().map(|name| name.text().to_string());
        let segments = path.segments().count();
        let type_position = path
            .syntax()
            .parent()
            .is_some_and(|parent| PathType::can_cast(parent.kind()))
            || record_constructor(path);
        let qualifier = path.qualifier();
        let alias_qualifier = qualifier.as_ref().filter(|qualifier| {
            qualifier
                .segment()
                .and_then(|part| part.name_ref())
                .is_some_and(|name| self.observes_error_name(name.text()))
        });
        // Bindings catch arbitrary explicit aliases. A use can require inference
        // only if it has a relevant name or more qualifiers than its position permits.
        self.inspected_paths += 1;
        if segments <= 2
            && (segments == 1 || !type_position)
            && !spelling
                .as_deref()
                .is_some_and(|name| self.observes_error_name(name))
            && alias_qualifier.is_none()
        {
            return Ok(());
        }
        let range = match expansion {
            None => path.syntax().text_range(),
            Some(expansion) => {
                let Some(origin) = self.authored_argument(path, expansion) else {
                    return Ok(());
                };
                origin
            }
        };
        let first = path.first_segment();
        let explicit_anchor = first
            .as_ref()
            .is_some_and(|segment| segment.type_anchor().is_some());
        if explicit_anchor {
            return Ok(());
        }
        let projection = segments > 1
            && first.as_ref().is_some_and(|segment| {
                segment.self_type_token().is_some()
                    || matches!(
                        self.resolve(&segment.parent_path()),
                        Some(PathResolution::TypeParam(_) | PathResolution::SelfType(_))
                    )
            });
        if projection {
            return Ok(());
        }
        let resolved = self.resolve(path);
        let definition = match resolved {
            Some(PathResolution::Def(definition)) => Some(definition),
            _ => None,
        };
        let nominal_type = definition.is_some_and(|definition| {
            matches!(
                definition,
                ModuleDef::Adt(_) | ModuleDef::Trait(_) | ModuleDef::TypeAlias(_)
            ) && definition.as_assoc_item(self.semantic.db).is_none()
        });
        let rule = if type_position && nominal_type && segments > 1 {
            Some("qualified_type")
        } else if segments > 2 {
            Some("qualified_call_or_value")
        } else if type_position && segments > 1 && resolved.is_none() {
            Some("unresolved_type_path")
        } else {
            None
        };
        if let Some(rule) = rule {
            let import = if rule == "qualified_type" {
                self.import_advice(path, expansion)?
            } else if rule == "qualified_call_or_value" {
                qualifier
                    .as_ref()
                    .map(|qualifier| self.import_advice(qualifier, expansion))
                    .transpose()?
                    .flatten()
            } else {
                None
            };
            self.record(range, rule, definition, None, import)?;
        }
        if let Some(definition) = definition {
            self.check_name(range, spelling.as_deref(), definition)?;
        }
        if let Some(qualifier) = alias_qualifier {
            if let Some(PathResolution::Def(definition)) = self.resolve(qualifier) {
                let spelling = qualifier
                    .segment()
                    .and_then(|part| part.name_ref())
                    .map(|name| name.text().to_string());
                let range = if expansion.is_some() {
                    range
                } else {
                    qualifier.syntax().text_range()
                };
                self.check_name(range, spelling.as_deref(), definition)?;
            }
        }
        Ok(())
    }

    fn resolve(&self, path: &SyntaxPath) -> Option<PathResolution<'db>> {
        // A procedural attribute removes its input item from HIR. Resolve the surviving
        // authored names in the compiled expansion, including its generic parameter scopes.
        let Some(token) = self.attributed_name(path) else {
            return self.resolve_in_scope(path);
        };
        let mut bindings = self
            .semantic
            .descend_into_macros_exact(token)
            .into_iter()
            .filter_map(|token| {
                let name = NameRef::cast(token.parent()?)?;
                let segment = PathSegment::cast(name.syntax().parent()?)?;
                let expanded = segment.parent_path();
                (expanded != *path && same_segment_names(path, &expanded)).then_some(expanded)
            })
            .filter_map(|expanded| {
                let db = self.semantic.db;
                let scope = self.semantic.scope(expanded.syntax())?;
                self.owns_module(scope.module().nearest_non_block_module(db))
                    .then(|| scope.speculative_resolve(&expanded))
                    .flatten()
            });
        match bindings.next() {
            Some(binding) => bindings.all(|other| other == binding).then_some(binding),
            None => self.resolve_in_scope(path),
        }
    }

    fn attributed_name(&self, path: &SyntaxPath) -> Option<SyntaxToken> {
        let attributed = path
            .syntax()
            .ancestors()
            .filter_map(Item::cast)
            .any(|item| {
                item.attrs().next().is_some()
                    && self.semantic.resolve_attr_macro_call(&item).is_some()
            });
        if !attributed {
            return None;
        }
        path.segment()?.name_ref()?.syntax().first_token()
    }

    fn resolve_in_scope(&self, path: &SyntaxPath) -> Option<PathResolution<'db>> {
        let db = self.semantic.db;
        let scope = self.semantic.scope(path.syntax())?;
        if self.owns_module(scope.module().nearest_non_block_module(db)) {
            // Expansion paths only reach this check when their original caller range was
            // verified. Use the actual lexical HIR namespace, including expanded locals
            // and generic parameters, without inferring the entire surrounding function.
            let lexical = scope.speculative_resolve(path);
            if lexical.is_some() || !record_constructor(path) {
                return lexical;
            }
            // Record literals and patterns need HIR's inferred variant when the lexical
            // namespace can resolve only the enum, especially behind a specialized alias.
            return self.semantic.resolve_path(path);
        }

        // A reused physical file can be loaded by multiple targets. Try the actual target's
        // namespace rather than using the binding from rust-analyzer's first source context.
        let names = path
            .segments()
            .map(|segment| Some(Name::new_root(segment.name_ref()?.text())))
            .collect::<Option<Vec<_>>>()?;
        let module = self.module_at(path.syntax())?;
        let mut bindings = module.resolve_mod_path(db, names)?;
        let definition = match bindings.next()? {
            ItemInNs::Types(item) | ItemInNs::Values(item) => item,
            ItemInNs::Macros(item) => item.into(),
        };
        Some(PathResolution::Def(definition))
    }

    fn observes_error_name(&self, name: &str) -> bool {
        standard_error_name(name) || self.error_aliases.contains(name)
    }

    fn owns_module(&self, compiled: Module) -> bool {
        let db = self.semantic.db;
        compiled.krate(db) == self.module.krate(db)
            && compiled.path_to_root(db).contains(&self.module)
    }

    fn module_at(&self, node: &SyntaxNode) -> Option<Module> {
        let db = self.semantic.db;
        let mut module = self.module;
        let mut inline = node
            .ancestors()
            .filter_map(SyntaxModule::cast)
            .filter_map(|declaration| declaration.name())
            .collect::<Vec<_>>();
        while let Some(name) = inline.pop() {
            let name = Name::new_root(name.text());
            module = module
                .children(db)
                .find(|child| child.name(db).as_ref() == Some(&name))?;
        }
        Some(module)
    }

    fn binding(&mut self, tree: &UseTree) -> AnyhowResult<()> {
        let Some(terminal) = tree
            .path()
            .and_then(|path| path.segment())
            .and_then(|part| part.name_ref())
        else {
            return Ok(());
        };
        if !standard_error_name(terminal.text()) {
            return Ok(());
        }
        let spelling = tree.rename().and_then(|rename| rename.name()).map_or_else(
            || terminal.text().to_string(),
            |name| name.text().to_string(),
        );
        let Some(module) = self.module_at(tree.syntax()) else {
            return Ok(());
        };
        let db = self.semantic.db;
        let name = Name::new_root(&spelling);
        let definition = module.resolve_mod_path(db, [name]).and_then(|mut items| {
            items.find_map(|item| match item {
                ItemInNs::Types(definition) => Some(definition),
                _ => None,
            })
        });
        if let Some(definition) = definition {
            self.check_name(tree.syntax().text_range(), Some(&spelling), definition)?;
        }
        Ok(())
    }

    fn check_name(
        &mut self,
        span: TextRange,
        spelling: Option<&str>,
        definition: ModuleDef,
    ) -> AnyhowResult<()> {
        let db = self.semantic.db;
        let Some(module) = definition.module(db) else {
            return Ok(());
        };
        let krate = module.krate(db);
        let name = krate.display_name(db).map(|name| name.to_string());
        let resolved = definition.canonical_path(db, krate.edition(db));
        let required = match (name.as_deref(), resolved.as_deref()) {
            (_, Some("io::error::Result")) if krate.is_builtin(db) => "StdResult",
            (_, Some("io::error::ErrorKind")) if krate.is_builtin(db) => "StdErrorKind",
            (Some("anyhow"), Some("Result")) if krate.origin(db).is_lib() => "AnyhowResult",
            _ => return Ok(()),
        };
        if spelling != Some(required) {
            self.record(
                span,
                "standard_error_alias",
                Some(definition),
                Some(required),
                None,
            )?;
        }
        Ok(())
    }

    fn record(
        &mut self,
        range: TextRange,
        rule: &'static str,
        definition: Option<ModuleDef>,
        expected_name: Option<&'static str>,
        import: Option<ImportAdvice>,
    ) -> AnyhowResult<()> {
        let span = Span::from(range);
        if self.seen.insert((span.start, span.end, rule)) {
            self.findings.push(Finding {
                span,
                rule,
                definition: definition
                    .map(|item| Definition::resolve(item, self.semantic.db, self.vfs))
                    .transpose()?,
                expected_name,
                import,
            });
        }
        Ok(())
    }

    fn import_advice(
        &self,
        subject: &SyntaxPath,
        expansion: Option<&Expansion<'_>>,
    ) -> AnyhowResult<Option<ImportAdvice>> {
        if subject
            .qualifiers()
            .filter_map(|path| path.segment())
            .any(|segment| segment.generic_arg_list().is_some())
        {
            return Ok(None);
        }
        let Some(name) = subject.segment().and_then(|segment| segment.name_ref()) else {
            return Ok(None);
        };
        let Some(PathResolution::Def(definition)) = self.resolve(subject) else {
            return Ok(None);
        };
        let db = self.semantic.db;
        if !matches!(
            definition,
            ModuleDef::Adt(_)
                | ModuleDef::Module(_)
                | ModuleDef::Trait(_)
                | ModuleDef::TypeAlias(_)
        ) || definition.as_assoc_item(db).is_some()
        {
            return Ok(None);
        }
        let authored = match expansion {
            None => {
                let start = subject.syntax().text_range().start();
                let replace = TextRange::new(start, name.syntax().text_range().end());
                let spelling = subject.syntax().text().slice(replace - start).to_string();
                self.module_at(subject.syntax())
                    .map(|module| (replace, spelling, module))
            }
            Some(expansion) => self.authored_import(subject, &name, expansion),
        };
        let Some((replace, path, module)) = authored else {
            return Ok(None);
        };
        let edition = module.krate(db).edition(db);
        Ok(Some(ImportAdvice {
            replace: replace.into(),
            path,
            module: module
                .path_segments(db)
                .map(|stem| stem.display(db, edition).to_string())
                .collect(),
            declaration: Definition::resolve(definition, db, self.vfs)?,
        }))
    }

    fn authored_import(
        &self,
        subject: &SyntaxPath,
        name: &NameRef,
        expansion: &Expansion<'_>,
    ) -> Option<(TextRange, String, Module)> {
        let origin = self.authored_argument(subject, expansion)?;
        let name = self.semantic.original_range_opt(name.syntax())?;
        if name.file_id.file_id(self.semantic.db) != self.file || !origin.contains_range(name.range)
        {
            return None;
        }
        let replace = TextRange::new(origin.start(), name.range.end());
        let spelling = expansion
            .source
            .text()
            .slice(replace - expansion.source.text_range().start())
            .to_string();
        let token = expansion
            .source
            .token_at_offset(replace.start())
            .right_biased()?;
        let scope = self.module_at(&token.parent()?)?;
        Some((replace, spelling, scope))
    }

    fn expansion(
        &mut self,
        call: &MacroCall,
        root: &SyntaxNode,
        parent: Option<&Expansion<'_>>,
    ) -> AnyhowResult<()> {
        let local = self
            .semantic
            .resolve_macro_call(call)
            .filter(|definition| body_test_macros::first_party(self.semantic.db, *definition));
        let Some(origin) = Expansion::at(call.syntax(), root, parent, local.is_some()) else {
            return Ok(());
        };
        if origin.in_body
            && local.is_some_and(|definition| {
                body_test_macros::selects_definition(self.semantic, call.syntax(), definition)
            })
        {
            self.record(
                origin.caller,
                "expanded_test_configuration",
                None,
                None,
                None,
            )?;
        }
        if !origin.first_party && !has_authored_macro_input(call) {
            return Ok(());
        }
        let Some(expanded) = self.semantic.expand_macro_call(call) else {
            return Ok(());
        };
        self.nodes(&expanded.value, Some(&origin))
    }

    fn attribute_expansion(
        &mut self,
        item: &Item,
        root: &SyntaxNode,
        parent: Option<&Expansion<'_>>,
    ) -> AnyhowResult<()> {
        let Some(definition) = self.semantic.resolve_attr_macro_call(item) else {
            return Ok(());
        };
        let local = body_test_macros::first_party(self.semantic.db, definition);
        // An external attribute such as Tokio's test wrapper can replace the entire
        // input body. Inspect the surviving authored macro arguments in that context.
        if !local
            && !item
                .syntax()
                .descendants()
                .filter_map(MacroCall::cast)
                .any(|call| has_authored_macro_input(&call))
        {
            return Ok(());
        }
        let Some(origin) = Expansion::at(item.syntax(), root, parent, local) else {
            return Ok(());
        };
        let expanded = self
            .semantic
            .expand_attr_macro(item)
            .context("Missing compiled attribute expansion for authored source")?;
        ensure!(
            expanded.err.is_none(),
            "Attribute expansion for authored source failed: {:?}",
            expanded.err
        );
        self.nodes(&expanded.value.value, Some(&origin))
    }

    fn derive_expansions(
        &mut self,
        meta: &Meta,
        site: &SyntaxNode,
        root: &SyntaxNode,
        parent: Option<&Expansion<'_>>,
    ) -> AnyhowResult<()> {
        let Some(definitions) = self.semantic.resolve_derive_macro(meta) else {
            return Ok(());
        };
        let local = |definition: &Option<_>| {
            definition.is_some_and(|definition| {
                body_test_macros::first_party(self.semantic.db, definition)
            })
        };
        if !definitions.iter().any(local) {
            return Ok(());
        }
        let Some(origin) = Expansion::at(site, root, parent, true) else {
            return Ok(());
        };
        let expanded = self
            .semantic
            .expand_derive_macro(meta)
            .context("Missing compiled derive expansion")?;
        ensure!(
            definitions.len() == expanded.len(),
            "Compiled derive expansion count changed"
        );
        for (definition, output) in definitions
            .iter()
            .zip(expanded)
            .filter(|(definition, _)| local(definition))
        {
            let output = output.context("Missing first-party derive output")?;
            ensure!(
                output.err.is_none(),
                "First-party derive expansion failed for {definition:?}: {:?}",
                output.err
            );
            self.nodes(&output.value, Some(&origin))?;
        }
        Ok(())
    }

    fn authored_argument(&self, path: &SyntaxPath, expansion: &Expansion<'_>) -> Option<TextRange> {
        let direct = self
            .semantic
            .original_range_opt(path.syntax())
            .filter(|mapped| mapped.file_id.file_id(self.semantic.db) == self.file)
            .map(|mapped| mapped.range);
        let spelling = path_tokens(path.syntax().text().to_string().as_str());
        let source_range = expansion.source.text_range();
        let original_spelling = |range: &TextRange| {
            expansion.caller.contains_range(*range)
                && source_range.contains_range(*range)
                && spelling
                    == path_tokens(
                        expansion
                            .source
                            .text()
                            .slice(*range - source_range.start())
                            .to_string()
                            .as_str(),
                    )
        };
        direct.filter(original_spelling).or_else(|| {
            // A nested macro can assemble a path from separately forwarded identifiers.
            // Accept that source range only when every identifier came from the same
            // caller, in order, and the complete authored spelling still matches.
            self.forwarded_identifiers(path).filter(original_spelling)
        })
    }

    fn forwarded_identifiers(&self, path: &SyntaxPath) -> Option<TextRange> {
        let mut identifiers = path.segments().map(|segment| {
            let name = segment.name_ref()?;
            self.semantic
                .original_range_opt(name.syntax())
                .filter(|mapped| mapped.file_id.file_id(self.semantic.db) == self.file)
                .map(|mapped| mapped.range)
        });
        let mut extent = identifiers.next()??;
        for range in identifiers {
            let range = range?;
            if range.start() < extent.end() {
                return None;
            }
            extent = extent.cover(range);
        }
        Some(extent)
    }
}

fn has_authored_macro_input(call: &MacroCall) -> bool {
    call.token_tree().is_some_and(|tokens| {
        tokens.syntax().descendants_with_tokens().any(|part| {
            part.as_token()
                .is_some_and(|token| matches!(token.text(), ":" | "::" | "!"))
        })
    })
}

fn record_constructor(path: &SyntaxPath) -> bool {
    path.syntax().parent().is_some_and(|parent| {
        RecordExpr::can_cast(parent.kind()) || RecordPat::can_cast(parent.kind())
    })
}

fn same_segment_names(authored: &SyntaxPath, expanded: &SyntaxPath) -> bool {
    fn prefix(segment: PathSegment) -> Option<(bool, String)> {
        let rooted = segment.coloncolon_token().is_some();
        let name = segment.syntax().children_with_tokens().find_map(|part| {
            if let Some(name) = part.clone().into_node().and_then(NameRef::cast) {
                return Some(name.text().to_string());
            }
            let token = part.into_token()?;
            matches!(token.text(), "crate" | "self" | "Self" | "super")
                .then(|| token.text().to_string())
        })?;
        Some((rooted, name))
    }
    authored
        .segments()
        .map(prefix)
        .eq(expanded.segments().map(prefix))
}

fn standard_error_name(spelling: &str) -> bool {
    matches!(spelling, "Result" | "ErrorKind")
}

fn error_alias_spellings(root: &SyntaxNode) -> BTreeSet<String> {
    root.descendants()
        .filter_map(UseTree::cast)
        .filter_map(|tree| {
            let terminal = tree.path()?.segment()?.name_ref()?;
            if !standard_error_name(terminal.text()) {
                return None;
            }
            Some(tree.rename()?.name()?.text().to_string())
        })
        .collect()
}

fn path_tokens(text: &str) -> String {
    text.chars().filter(|part| !part.is_whitespace()).collect()
}
