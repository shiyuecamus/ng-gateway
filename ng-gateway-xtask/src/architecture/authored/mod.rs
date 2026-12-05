//! Inspect authored Rust rules with exact source provenance.

use serde_json::Value;
mod body_test_cfg;
mod coverage;
mod native_macro_inputs;
mod native_macro_policy;
mod native_macro_test;
#[path = "native_review.rs"]
mod native_review;

use super::{
    ambient_policy, dependency_graph, error_policy, fallible_policy,
    fixture_inputs::FixtureInputs,
    glob_policy, macro_policy, module_layout, resource_policy, serde_flow_policy,
    vendor_provenance,
    workspace::{git_paths, Workspace},
};
use crate::{
    architecture::{
        ambient_policy::Report as AmbientPolicyReport,
        authored::{
            coverage::SelectedReadback, native_macro_inputs::Candidate,
            native_macro_policy::Report as NativeMacroPolicyReport, native_macro_test::Scope,
            native_review::Summary,
        },
        contract_policy::Report as ContractPolicyReport,
        dependency_graph::Report as DependencyGraphReport,
        error_policy::Report as ErrorPolicyReport,
        fallible_policy::Report as FalliblePolicyReport,
        function_policy::Report as FunctionPolicyReport,
        glob_policy::Report as GlobPolicyReport,
        lint_inputs::Report as LintInputsReport,
        macro_policy::Report as MacroPolicyReport,
        module_layout::Report as ModuleLayoutReport,
        public_surface_policy::Report as PublicSurfacePolicyReport,
        resource_policy::Report as ResourcePolicyReport,
        semantic_receipt::{Assembly, Identity},
        serde_flow_policy::Report as SerdeFlowPolicyReport,
        use_site_policy::Report as UseSitePolicyReport,
        vendor_provenance::Report as VendorProvenanceReport,
    },
    protocol_boundary::{self, Overview},
    sdk_public_paths, test_layout,
};
use anyhow::{anyhow, ensure, Context, Result as AnyhowResult};
use heck::ToSnakeCase;
use proc_macro2::{extra, Span, TokenTree};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet},
    fs,
    io::{self, ErrorKind as StdErrorKind, Write},
    mem,
    path::{Component, Path, PathBuf},
    process::Command,
};
use syn::{
    parse::ParseStream,
    punctuated::Punctuated,
    spanned::Spanned,
    visit::{self, Visit},
    Attribute, Block, Error as SynError, ExprUnsafe, File, ForeignItem, ForeignItemFn, Ident,
    ImplItem, ImplItemFn, Item, ItemFn, ItemForeignMod, ItemImpl, ItemMod, ItemTrait, ItemUse,
    Macro, Meta, Result as SynResult, Safety, Signature, StaticMutability, Token, TraitItem,
    TraitItemFn, TypeFnPtr, UseRename, UseTree, Visibility,
};

pub(crate) const FORWARDING_IMPORT: &str = "AR005";
const IMPORT_HEADER: &str = "RS001";
const BLOCK_IMPORT: &str = "RS002";
const IDENTICAL_ALIAS: &str = "RS004";
const LINT_SUPPRESSION: &str = "RS006";
const NATIVE_SAFETY: &str = "RS007";
const INLINE_POLICY: &str = "RS008";
const FUNCTION_NAME: &str = "FD001";

/// Select the report emitted by the common authored-source inventory.
pub(crate) enum Inspection {
    Architecture { json: bool },
    FunctionAudit { json: bool, require_reviewed: bool },
}

/// One rule result whose offsets can be replayed against the reported source.
#[derive(Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Finding {
    pub(crate) rule_id: &'static str,
    severity: &'static str,
    line: usize,
    column: usize,
    byte_start: usize,
    byte_end: usize,
    module: Vec<String>,
    reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    related: Option<Position>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_item: Option<Position>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
struct Position {
    line: usize,
    column: usize,
    byte_start: usize,
    byte_end: usize,
}

#[derive(Serialize)]
struct SourceFinding<'a> {
    package: &'a str,
    file: PathBuf,
    #[serde(flatten)]
    finding: Finding,
}

#[derive(Serialize)]
struct SourceFailure {
    file: PathBuf,
    message: String,
}

/// Original source coordinates for a test selector in an executable body.
#[derive(Serialize)]
struct SourceTestConfiguration<'a> {
    package: &'a str,
    file: PathBuf,
    #[serde(flatten)]
    position: Position,
}

#[derive(Serialize)]
struct SourceNativeMacroCandidate<'a> {
    package: &'a str,
    file: PathBuf,
    #[serde(flatten)]
    candidate: Candidate,
}

/// A name-based review candidate anchored to the complete authored definition.
#[derive(Serialize)]
struct FunctionReview {
    rule_id: &'static str,
    severity: &'static str,
    kind: &'static str,
    name: String,
    words: usize,
    module: Vec<String>,
    #[serde(flatten)]
    span: Position,
    item_byte_start: usize,
    item_byte_end: usize,
}

#[derive(Serialize)]
struct SourceFunctionReview<'a> {
    package: &'a str,
    file: PathBuf,
    item_sha256: String,
    #[serde(flatten)]
    review: FunctionReview,
}

/// A recorded decision to retain one particular function name.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FunctionNameDecision {
    package: String,
    file: PathBuf,
    module: Vec<String>,
    kind: String,
    item: String,
    source_sha256: String,
    reason: String,
}

struct FunctionNameResults<'report, 'source> {
    unreviewed: Vec<&'report SourceFunctionReview<'source>>,
    approved: Vec<&'report FunctionNameDecision>,
    expired: Vec<&'report FunctionNameDecision>,
}

fn function_name_decisions(root: &Path) -> AnyhowResult<Vec<FunctionNameDecision>> {
    let ledger = root.join("ng-gateway-xtask/verification/ledger.json");
    let ledger: Value =
        serde_json::from_slice(&fs::read(&ledger).context("Read Phase-01 review ledger")?)?;
    let groups = ledger["decisions"]
        .as_array()
        .context("Missing Phase-01 decisions")?;
    let mut decisions = Vec::new();
    for group in groups.iter().filter(|group| group["rule"] == FUNCTION_NAME) {
        let entries: Vec<FunctionNameDecision> = serde_json::from_value(group["items"].clone())
            .context("Read FD001 function-name decisions")?;
        ensure!(!entries.is_empty(), "Empty FD001 decision group");
        decisions.extend(entries);
    }
    Ok(decisions)
}

fn review_function_names<'report, 'source>(
    current: &'report [SourceFunctionReview<'source>],
    decisions: &'report [FunctionNameDecision],
) -> AnyhowResult<FunctionNameResults<'report, 'source>> {
    let mut indexed = BTreeMap::new();
    for entry in decisions {
        ensure!(
            !entry.package.is_empty()
                && !entry.item.is_empty()
                && !entry.kind.is_empty()
                && !entry.reason.trim().is_empty()
                && entry
                    .file
                    .extension()
                    .is_some_and(|extension| extension == "rs")
                && entry
                    .file
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
                && entry.source_sha256.len() == 64
                && entry
                    .source_sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "Invalid FD001 decision for {}::{}",
            entry.file.display(),
            entry.item
        );
        let key = (
            entry.package.as_str(),
            entry.file.as_path(),
            entry.module.as_slice(),
            entry.kind.as_str(),
            entry.item.as_str(),
            entry.source_sha256.as_str(),
        );
        ensure!(
            indexed.insert(key, entry).is_none(),
            "Duplicate FD001 decision for {}::{}",
            entry.file.display(),
            entry.item
        );
    }
    let mut result = FunctionNameResults {
        unreviewed: Vec::new(),
        approved: Vec::new(),
        expired: Vec::new(),
    };
    let mut matched = BTreeSet::new();
    for candidate in current {
        let key = (
            candidate.package,
            candidate.file.as_path(),
            candidate.review.module.as_slice(),
            candidate.review.kind,
            candidate.review.name.as_str(),
            candidate.item_sha256.as_str(),
        );
        if let Some(decision) = indexed.get(&key) {
            ensure!(
                matched.insert(key),
                "Ambiguous FD001 decision for {}::{}",
                candidate.file.display(),
                candidate.review.name
            );
            result.approved.push(*decision);
        } else {
            result.unreviewed.push(candidate);
        }
    }
    result.expired.extend(
        indexed
            .into_iter()
            .filter_map(|(key, decision)| (!matched.contains(&key)).then_some(decision)),
    );
    Ok(result)
}

#[derive(Serialize)]
struct Report<'a> {
    schema_version: u8,
    phase: &'static str,
    scope: &'static str,
    coverage: &'static str,
    required_coverage: Vec<&'static str>,
    rules_inspected: Vec<&'static str>,
    authored_source_sha256: String,
    files_scanned: usize,
    fixture_rust_inputs: &'a BTreeMap<PathBuf, String>,
    vendor_sources_pending: usize,
    vendor_provenance: VendorProvenanceReport,
    absent_git_sources: Vec<PathBuf>,
    module_layout: ModuleLayoutReport,
    findings: Vec<SourceFinding<'a>>,
    verified_observations: Vec<SourceFinding<'a>>,
    compiled_native_macros: Option<NativeMacroPolicyReport>,
    native_macro_candidates: Vec<SourceNativeMacroCandidate<'a>>,
    function_reviews: Vec<SourceFunctionReview<'a>>,
    source_failures: Vec<SourceFailure>,
    function_body_test_configuration: Vec<SourceTestConfiguration<'a>>,
    dependency_graph: DependencyGraphReport,
    semantic_identity: Option<Identity>,
    missing_semantic_scopes: Vec<&'static str>,
    compiled_public_surface: Option<PublicSurfacePolicyReport>,
    compiled_ambient_calls: Option<AmbientPolicyReport>,
    compiled_function_bodies: Option<FunctionPolicyReport>,
    compiled_macro_dependencies: Option<MacroPolicyReport>,
    compiled_resources: Option<ResourcePolicyReport>,
    compiled_imports: Option<GlobPolicyReport>,
    compiled_use_sites: Option<UseSitePolicyReport>,
    compiled_fallible_methods: Option<FalliblePolicyReport>,
    compiled_error_conversions: Option<ErrorPolicyReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verified_contract_rules: Option<ContractPolicyReport>,
    compiled_serde_flows: Option<SerdeFlowPolicyReport>,
    lint_inputs: LintInputsReport,
    protocol_boundaries: ProtocolBoundaries,
    public_paths: SourceCheck,
    test_layout: SourceCheck,
    native_reviews: Summary,
}

#[derive(Serialize)]
struct ArchitectureOutput<'report, 'source> {
    #[serde(flatten)]
    report: &'report Report<'source>,
    #[serde(flatten)]
    selected: &'report SelectedReadback,
}

#[derive(Serialize)]
struct FunctionAudit<'report, 'source> {
    phase: &'static str,
    scope: &'static str,
    coverage: &'static str,
    require_reviewed: bool,
    authored_source_sha256: &'report str,
    fixture_rust_inputs: &'report BTreeMap<PathBuf, String>,
    vendor_provenance: &'report VendorProvenanceReport,
    required_family_reports: [&'static str; 4],
    #[serde(flatten)]
    selected: &'report SelectedReadback,
    verified_observations: &'report [SourceFinding<'source>],
    compiled_native_macros: Option<&'report NativeMacroPolicyReport>,
    native_macro_candidates: &'report [SourceNativeMacroCandidate<'source>],
    source_failures: &'report [SourceFailure],
    function_body_test_configuration: &'report [SourceTestConfiguration<'source>],
    rules_inspected: &'report [&'static str],
    findings: &'report [SourceFinding<'source>],
    dependency_graph: &'report DependencyGraphReport,
    compiled_public_surface: Option<&'report PublicSurfacePolicyReport>,
    compiled_ambient_calls: Option<&'report AmbientPolicyReport>,
    compiled_resources: Option<&'report ResourcePolicyReport>,
    compiled_imports: Option<&'report GlobPolicyReport>,
    compiled_use_sites: Option<&'report UseSitePolicyReport>,
    lint_inputs: &'report LintInputsReport,
    unreviewed: Vec<&'report SourceFunctionReview<'source>>,
    approved_function_names: Vec<&'report FunctionNameDecision>,
    expired_function_names: Vec<&'report FunctionNameDecision>,
    authored_reviews: Vec<&'report SourceFinding<'source>>,
    compiled_function_bodies: Option<&'report FunctionPolicyReport>,
    compiled_macro_dependencies: Option<&'report MacroPolicyReport>,
    compiled_fallible_methods: Option<&'report FalliblePolicyReport>,
    compiled_error_conversions: Option<&'report ErrorPolicyReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verified_contract_rules: Option<&'report ContractPolicyReport>,
    compiled_serde_flows: Option<&'report SerdeFlowPolicyReport>,
    semantic_identity: Option<&'report Identity>,
    missing_semantic_scopes: &'report [&'static str],
    native_reviews: &'report Summary,
    module_layout: &'report ModuleLayoutReport,
    protocol_boundaries: &'report ProtocolBoundaries,
    public_paths: &'report SourceCheck,
    test_layout: &'report SourceCheck,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ProtocolBoundaries {
    Checked {
        overview: Overview,
    },
    Violation {
        rule_id: &'static str,
        severity: &'static str,
        reason: String,
    },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum SourceCheck {
    Checked { count: usize },
    Violation { reason: String },
}

impl From<AnyhowResult<usize>> for SourceCheck {
    fn from(outcome: AnyhowResult<usize>) -> Self {
        match outcome {
            Ok(count) => Self::Checked { count },
            Err(error) => Self::Violation {
                reason: format!("{error:#}"),
            },
        }
    }
}

impl SourceCheck {
    fn write_text(&self, name: &str, output: &mut impl Write) -> AnyhowResult<()> {
        match self {
            Self::Checked { count } => writeln!(output, "{name} checked: {count}")?,
            Self::Violation { reason } => writeln!(output, "{name} violation: {reason}")?,
        }
        Ok(())
    }
}

struct InspectedSource {
    findings: Vec<Finding>,
    native_macro_candidates: Vec<Candidate>,
    function_reviews: Vec<FunctionReview>,
    test_configuration: Vec<Position>,
}

#[derive(Default)]
struct Rules<'a> {
    findings: Vec<Finding>,
    native_macro_candidates: Vec<Candidate>,
    function_reviews: Vec<FunctionReview>,
    collect_function_names: bool,
    modules: Vec<String>,
    block_depth: usize,
    enclosing_item: Option<Position>,
    enclosing_module_function: bool,
    prefix_bytes: usize,
    unused_lints: Option<&'a BTreeSet<String>>,
    attribute_error: Option<SynError>,
}

impl Rules<'_> {
    fn function_name(&mut self, signature: &Signature, item: Span, kind: &'static str) {
        if !self.collect_function_names {
            return;
        }
        let authored = signature.ident.to_string();
        let name = authored.strip_prefix("r#").unwrap_or(&authored);
        let normalized = name.to_snake_case();
        let words = normalized
            .split('_')
            .filter(|word| !word.is_empty())
            .count();
        if words > 4 {
            let item = self.position(item);
            self.function_reviews.push(FunctionReview {
                rule_id: FUNCTION_NAME,
                severity: "review",
                kind,
                name: name.to_owned(),
                words,
                module: self.modules.clone(),
                span: self.position(signature.ident.span()),
                item_byte_start: item.byte_start,
                item_byte_end: item.byte_end,
            });
        }
    }

    fn record(&mut self, rule_id: &'static str, token: Span, reason: &'static str) {
        self.record_related(rule_id, token, reason, None);
    }

    fn record_related(
        &mut self,
        rule_id: &'static str,
        token: Span,
        reason: &'static str,
        related: Option<Span>,
    ) {
        self.record_finding(rule_id, token, reason, related, "hard");
    }

    fn record_finding(
        &mut self,
        rule_id: &'static str,
        token: Span,
        reason: &'static str,
        related: Option<Span>,
        severity: &'static str,
    ) {
        let position = self.position(token);
        let related = related.map(|span| self.position(span));
        self.findings.push(Finding {
            rule_id,
            severity,
            line: position.line,
            column: position.column,
            byte_start: position.byte_start,
            byte_end: position.byte_end,
            module: self.modules.clone(),
            reason,
            related,
            native_item: self.enclosing_item.filter(|_| rule_id == NATIVE_SAFETY),
        });
    }

    fn position(&self, token: Span) -> Position {
        let position = token.start();
        let range = token.byte_range();
        Position {
            line: position.line,
            column: position.column,
            byte_start: self.prefix_bytes + range.start,
            byte_end: self.prefix_bytes + range.end,
        }
    }

    fn inspect_header(&mut self, items: &[Item]) {
        let mut first_definition = None;
        let mut roots = BTreeMap::new();
        for item in items {
            let Item::Use(import) = item else {
                if first_definition.is_none() {
                    first_definition = unconditional_definition(item);
                }
                continue;
            };
            if is_conditional(&import.attrs) {
                continue;
            }
            if let Some(previous) = first_definition {
                self.record_related(
                    IMPORT_HEADER,
                    import.use_token.span,
                    "Import appears after a definition in the same module",
                    Some(previous),
                );
            }
            if !import.attrs.is_empty() || !matches!(import.vis, Visibility::Inherited) {
                continue;
            }
            let mut identifiers = BTreeSet::new();
            import_roots(&import.tree, &mut identifiers);
            for name in identifiers {
                let key = (import.leading_colon.is_some(), name);
                match roots.entry(key) {
                    Entry::Occupied(previous) => self.record_related(
                        IMPORT_HEADER,
                        import.use_token.span,
                        "Imports with the same plain root belong in a single use tree",
                        Some(*previous.get()),
                    ),
                    Entry::Vacant(entry) => {
                        entry.insert(import.use_token.span);
                    }
                }
            }
        }
    }

    fn native_boundary(&mut self, span: Span) {
        self.record(
            NATIVE_SAFETY,
            span,
            "Native Rust requires a source-bound boundary audit",
        );
    }

    fn attribute(&mut self, meta: &Meta, unused_lints: &BTreeSet<String>) -> SynResult<()> {
        if native_attribute(meta) {
            self.native_boundary(meta.path().span());
            return Ok(());
        }
        if matches!(meta, Meta::Path(path) if path.is_ident("inline")) {
            self.record(
                INLINE_POLICY,
                meta.path().span(),
                "Explicit inlining requires a repeatable source- and profile-bound benchmark",
            );
            return Ok(());
        }
        let Meta::List(list) = meta else {
            return Ok(());
        };
        if list.path.is_ident("unsafe") {
            let inner = list.parse_args::<Meta>()?;
            let span = if native_attribute(&inner) {
                inner.path().span()
            } else {
                list.path.span()
            };
            self.native_boundary(span);
        } else if list.path.is_ident("cfg_attr") {
            let conditional = list.parse_args_with(|input: ParseStream<'_>| {
                // The predicate is one top-level argument. Token-tree groups keep
                // the commas of all()/any()/not() inside that argument.
                let _: TokenTree = input.parse()?;
                while !input.is_empty() && !input.peek(Token![,]) {
                    let _: TokenTree = input.parse()?;
                }
                if input.is_empty() {
                    return Ok(Punctuated::<Meta, Token![,]>::new());
                }
                input.parse::<Token![,]>()?;
                Punctuated::<Meta, Token![,]>::parse_terminated(input)
            })?;
            for branch in &conditional {
                self.attribute(branch, unused_lints)?;
            }
        } else if list.path.is_ident("allow") || list.path.is_ident("expect") {
            for setting in list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)? {
                let Meta::Path(path) = setting else {
                    continue;
                };
                let covered = path.segments.first().is_some_and(|first| {
                    (path.segments.len() > 1 && first.ident == "clippy")
                        || (path.segments.len() == 1
                            && unused_lints.contains(&first.ident.to_string()))
                });
                if covered {
                    self.record(
                        LINT_SUPPRESSION,
                        path.span(),
                        "Lint suppression covers a required Clippy or Rust unused-code check",
                    );
                }
            }
        } else if list.path.is_ident("inline") {
            let modes = list.parse_args_with(Punctuated::<Ident, Token![,]>::parse_terminated)?;
            let mode = modes.first().filter(|_| modes.len() == 1).ok_or_else(|| {
                SynError::new(list.path.span(), "Expected one Rust inlining mode")
            })?;
            if mode == "always" {
                self.record(
                    INLINE_POLICY,
                    mode.span(),
                    "Forced inlining is forbidden by the Gateway code generation policy",
                );
            } else if mode == "never" {
                self.record_finding(
                    INLINE_POLICY,
                    mode.span(),
                    "Review the purpose and compiled lifetime of disabled inlining",
                    None,
                    "review",
                );
            } else {
                return Err(SynError::new(mode.span(), "Unsupported Rust inlining mode"));
            }
        }
        Ok(())
    }
}

fn is_conditional(attributes: &[Attribute]) -> bool {
    attributes
        .iter()
        .any(|attribute| attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr"))
}

fn unconditional_definition(item: &Item) -> Option<Span> {
    let (span, attributes) = match item {
        Item::Fn(item) => (item.sig.ident.span(), &item.attrs),
        Item::Struct(item) => (item.ident.span(), &item.attrs),
        Item::Enum(item) => (item.ident.span(), &item.attrs),
        Item::Union(item) => (item.ident.span(), &item.attrs),
        Item::Const(item) => (item.ident.span(), &item.attrs),
        Item::Static(item) => (item.ident.span(), &item.attrs),
        Item::Type(item) => (item.ident.span(), &item.attrs),
        Item::Trait(item) => (item.ident.span(), &item.attrs),
        Item::TraitAlias(item) => (item.ident.span(), &item.attrs),
        Item::Impl(item) => (item.impl_token.span, &item.attrs),
        Item::ForeignMod(item) => (item.abi.extern_token.span, &item.attrs),
        _ => return None,
    };
    (!is_conditional(attributes)).then_some(span)
}

fn import_roots(tree: &UseTree, roots: &mut BTreeSet<String>) {
    let root = match tree {
        UseTree::Path(path) => &path.ident,
        UseTree::Name(name) => &name.ident,
        UseTree::Rename(rename) => &rename.ident,
        UseTree::Group(group) => {
            for child in &group.items {
                import_roots(child, roots);
            }
            return;
        }
        UseTree::Glob(_) => return,
    };
    roots.insert(root.to_string());
}

fn native_attribute(meta: &Meta) -> bool {
    let path = meta.path();
    path.is_ident("no_mangle")
        || path.is_ident("export_name")
        || path.is_ident("link_section")
        || path.is_ident("naked")
}

impl<'ast> Visit<'ast> for Rules<'_> {
    fn visit_file(&mut self, file: &'ast File) {
        self.inspect_header(&file.items);
        visit::visit_file(self, file);
    }

    fn visit_item_mod(&mut self, module: &'ast ItemMod) {
        self.modules.push(module.ident.to_string());
        if self.block_depth == 0 {
            if let Some((_, items)) = &module.content {
                self.inspect_header(items);
            }
        }
        visit::visit_item_mod(self, module);
        self.modules.pop();
    }

    fn visit_item(&mut self, item: &'ast Item) {
        let position = self.position(item.span());
        let original = self.enclosing_item.replace(position);
        let module_function = self.block_depth == 0 && matches!(item, Item::Fn(_));
        let outer_function = mem::replace(&mut self.enclosing_module_function, module_function);
        visit::visit_item(self, item);
        self.enclosing_item = original;
        self.enclosing_module_function = outer_function;
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        let position = self.position(item.span());
        let original = self.enclosing_item.replace(position);
        visit::visit_impl_item(self, item);
        self.enclosing_item = original;
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        let position = self.position(item.span());
        let original = self.enclosing_item.replace(position);
        visit::visit_trait_item(self, item);
        self.enclosing_item = original;
    }

    fn visit_foreign_item(&mut self, item: &'ast ForeignItem) {
        let position = self.position(item.span());
        let original = self.enclosing_item.replace(position);
        visit::visit_foreign_item(self, item);
        self.enclosing_item = original;
    }

    fn visit_block(&mut self, block: &'ast Block) {
        self.block_depth += 1;
        visit::visit_block(self, block);
        self.block_depth -= 1;
    }

    fn visit_item_fn(&mut self, function: &'ast ItemFn) {
        self.function_name(&function.sig, function.span(), "free_function");
        visit::visit_item_fn(self, function);
    }

    fn visit_impl_item_fn(&mut self, function: &'ast ImplItemFn) {
        self.function_name(&function.sig, function.span(), "implementation_method");
        visit::visit_impl_item_fn(self, function);
    }

    fn visit_trait_item_fn(&mut self, function: &'ast TraitItemFn) {
        self.function_name(&function.sig, function.span(), "trait_method");
        visit::visit_trait_item_fn(self, function);
    }

    fn visit_foreign_item_fn(&mut self, function: &'ast ForeignItemFn) {
        self.function_name(&function.sig, function.span(), "foreign_function");
        visit::visit_foreign_item_fn(self, function);
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        let public = match &item.vis {
            Visibility::Public(token) => Some(token.span),
            Visibility::Restricted(visibility) => Some(visibility.pub_token.span),
            Visibility::Inherited => None,
        };
        if let Some(span) = public {
            self.record(
                FORWARDING_IMPORT,
                span,
                "Explicitly visible forwarding imports expose a second definition path",
            );
        }
        if self.block_depth > 0 {
            self.record(
                BLOCK_IMPORT,
                item.use_token.span,
                "Imports belong to the module header outside executable blocks",
            );
        }
        visit::visit_item_use(self, item);
    }

    fn visit_use_rename(&mut self, rename: &'ast UseRename) {
        let imported = rename.ident.to_string();
        let binding = rename.rename.to_string();
        if imported.strip_prefix("r#").unwrap_or(&imported)
            == binding.strip_prefix("r#").unwrap_or(&binding)
        {
            self.record_related(
                IDENTICAL_ALIAS,
                rename.rename.span(),
                "Import alias repeats the original symbol",
                Some(rename.ident.span()),
            );
        }
    }

    fn visit_attribute(&mut self, attribute: &'ast Attribute) {
        if let Some(unused_lints) = self.unused_lints {
            if let Err(failure) = self.attribute(&attribute.meta, unused_lints) {
                if let Some(prior) = &mut self.attribute_error {
                    prior.combine(failure);
                } else {
                    self.attribute_error = Some(failure);
                }
            }
        }
        visit::visit_attribute(self, attribute);
    }

    fn visit_safety(&mut self, safety: &'ast Safety) {
        if let Safety::Unsafe(token) = safety {
            self.native_boundary(token.span);
        }
    }

    fn visit_static_mutability(&mut self, mutability: &'ast StaticMutability) {
        if let StaticMutability::Mut(token) = mutability {
            self.native_boundary(token.span);
        }
    }

    fn visit_macro(&mut self, call: &'ast Macro) {
        if let Some(candidate) = Candidate::inspect(self, call) {
            self.native_macro_candidates.push(candidate);
        }
        visit::visit_macro(self, call);
    }

    fn visit_expr_unsafe(&mut self, block: &'ast ExprUnsafe) {
        self.native_boundary(block.unsafe_token.span);
        visit::visit_expr_unsafe(self, block);
    }

    fn visit_type_fn_ptr(&mut self, pointer: &'ast TypeFnPtr) {
        if let Some(token) = pointer.unsafety {
            self.native_boundary(token.span);
        }
        visit::visit_type_fn_ptr(self, pointer);
    }

    fn visit_item_impl(&mut self, implementation: &'ast ItemImpl) {
        if let Some(token) = implementation.unsafety {
            self.native_boundary(token.span);
        }
        visit::visit_item_impl(self, implementation);
    }

    fn visit_item_trait(&mut self, trait_: &'ast ItemTrait) {
        if let Some(token) = trait_.unsafety {
            self.native_boundary(token.span);
        }
        visit::visit_item_trait(self, trait_);
    }

    fn visit_item_foreign_mod(&mut self, foreign: &'ast ItemForeignMod) {
        self.native_boundary(
            foreign
                .unsafety
                .map_or(foreign.abi.extern_token.span, |token| token.span),
        );
        visit::visit_item_foreign_mod(self, foreign);
    }
}

/// Return findings without retaining any parser spans between source files.
pub(crate) fn inspect_imports(source: &str) -> AnyhowResult<Vec<Finding>> {
    Ok(inspect(source, None, false, None)?.findings)
}

fn inspect(
    source: &str,
    unused_lints: Option<&BTreeSet<String>>,
    collect_function_names: bool,
    fixture_context: Option<(&FixtureInputs, &Path, &Path, bool)>,
) -> AnyhowResult<InspectedSource> {
    let result = syn::parse_file(source)
        .map_err(|error| anyhow!("Invalid Rust syntax: {error}"))
        .and_then(|syntax| {
            if let Some((fixtures, file, package, crate_entry)) = fixture_context {
                fixtures.check_references(file, package, crate_entry, &syntax)?;
            }
            let bom = source
                .strip_prefix('\u{feff}')
                .map_or(0, |_| '\u{feff}'.len_utf8());
            let mut rules = Rules {
                prefix_bytes: bom + syntax.shebang.as_ref().map_or(0, String::len),
                unused_lints,
                collect_function_names,
                ..Rules::default()
            };
            rules.visit_file(&syntax);
            if let Some(error) = rules.attribute_error {
                return Err(anyhow!("Unsupported rule attribute: {error}"));
            }
            let test_configuration = body_test_cfg::inspect(&syntax)
                .into_iter()
                .map(|span| rules.position(span))
                .collect();
            Ok(InspectedSource {
                findings: rules.findings,
                native_macro_candidates: rules.native_macro_candidates,
                function_reviews: rules.function_reviews,
                test_configuration,
            })
        });
    // This analyzer has copied all coordinates into ordinary integers. Dropping the
    // fallback map avoids accumulating every source file on the analysis thread.
    extra::invalidate_current_thread_spans();
    result
}

/// Read all current first-party Cargo sources, including edited and untracked files.
pub(crate) fn check(root: &Path, inspection: Inspection) -> AnyhowResult<()> {
    let root = root.canonicalize().context("Resolve architecture root")?;
    let bindings = Command::new("python3.13")
        .args([
            "-B",
            "ng-gateway-xtask/verification/check.py",
            "--verify-bindings",
        ])
        .current_dir(&root)
        .output()
        .context("Verify Phase-01 source deliveries")?;
    ensure!(
        bindings.status.success(),
        "Phase-01 source delivery verification failed: {}",
        String::from_utf8_lossy(&bindings.stderr).trim()
    );
    let product = Workspace::load(&root)?;
    let semantic = Workspace::load(&root.join("ng-gateway-xtask/semantic"))?;
    let unused_lints = unused_lints(&root)?;
    let members = product.first_party().chain(semantic.first_party());
    let mut owners = BTreeMap::new();
    let mut targets = BTreeSet::new();
    let mut layout_roots = Vec::new();
    for member in members {
        ensure!(
            owners.insert(member.root(), member.name.as_str()).is_none(),
            "Multiple first-party Cargo packages in {}",
            member.root().display()
        );
        for target in &member.targets {
            let relative = target.src_path.strip_prefix(&root).with_context(|| {
                format!(
                    "Cargo target outside the workspace: {}",
                    target.src_path.display()
                )
            })?;
            targets.insert(relative.to_path_buf());
            layout_roots.push((target.src_path.clone(), member.name.clone()));
        }
    }
    let mut paths = git_paths(&root, &["*.rs"])?;
    let fixtures = FixtureInputs::load(&root, &paths, &targets)?;
    paths.extend(targets.iter().cloned());
    let dependency_graph = dependency_graph::inspect(&root)?;
    let vendor_provenance =
        vendor_provenance::inspect(&root, &paths, &dependency_graph.vendor_packages)?;
    let mut assembly = Assembly::discover(&root)?;
    let compiled_public_surface =
        PublicSurfacePolicyReport::read(&root, &product, &dependency_graph, &mut assembly)?;
    let compiled_ambient_calls = AmbientPolicyReport::read(&root, &product, &mut assembly)?;
    let compiled_function_bodies = FunctionPolicyReport::read(&root, &product, &mut assembly)?;
    let compiled_macro_dependencies =
        MacroPolicyReport::read(&root, &product, &dependency_graph, &mut assembly)?;
    let compiled_resources =
        ResourcePolicyReport::read(&root, &product, &dependency_graph, &mut assembly)?;
    let compiled_imports = GlobPolicyReport::read(&root, &product, &mut assembly)?;
    let compiled_use_sites =
        UseSitePolicyReport::read(&root, &product, &semantic, &mut assembly, None)?;
    let compiled_fallible_methods = FalliblePolicyReport::read(&root, &product, &mut assembly)?;
    let compiled_error_conversions = ErrorPolicyReport::read(&root, &product, &mut assembly)?;
    let verified_contract_rules = ContractPolicyReport::read(&root)?;
    let compiled_serde_flows =
        SerdeFlowPolicyReport::read(&root, &product, &dependency_graph, &mut assembly)?;
    let mut layout = module_layout::inspect(&root, &layout_roots);
    layout.bind_compiled(&root, &product, &semantic, &mut assembly)?;
    let mut report = Report {
        schema_version: 1,
        phase: "P01",
        scope: "first_party_architecture",
        coverage: "incomplete",
        required_coverage: Vec::new(),
        rules_inspected: vec![
            "AR001",
            "AR003",
            FORWARDING_IMPORT,
            "AR009",
            IMPORT_HEADER,
            BLOCK_IMPORT,
            IDENTICAL_ALIAS,
            LINT_SUPPRESSION,
            NATIVE_SAFETY,
            INLINE_POLICY,
            FUNCTION_NAME,
        ],
        authored_source_sha256: String::new(),
        files_scanned: 0,
        fixture_rust_inputs: fixtures.rust_sources(),
        vendor_sources_pending: vendor_provenance.unverified_sources,
        vendor_provenance,
        absent_git_sources: Vec::new(),
        module_layout: layout,
        findings: Vec::new(),
        verified_observations: Vec::new(),
        compiled_native_macros: None,
        native_macro_candidates: Vec::new(),
        function_reviews: Vec::new(),
        source_failures: Vec::new(),
        function_body_test_configuration: Vec::new(),
        dependency_graph,
        semantic_identity: assembly.identity(),
        missing_semantic_scopes: assembly.missing_scopes().to_vec(),
        compiled_public_surface,
        compiled_ambient_calls,
        compiled_function_bodies,
        compiled_macro_dependencies,
        compiled_resources,
        compiled_imports,
        compiled_use_sites,
        compiled_fallible_methods,
        compiled_error_conversions,
        verified_contract_rules,
        compiled_serde_flows,
        lint_inputs: LintInputsReport::inspect(&root, &product, &semantic, &unused_lints)?,
        native_reviews: Summary::default(),
        public_paths: sdk_public_paths::inspect(&product).into(),
        test_layout: test_layout::inspect(&product).into(),
        protocol_boundaries: match protocol_boundary::inspect(&root, &product) {
            Ok(overview) => ProtocolBoundaries::Checked { overview },
            Err(error) => ProtocolBoundaries::Violation {
                rule_id: "AR009",
                severity: "hard",
                reason: format!("{error:#}"),
            },
        },
    };
    if let Some(surface) = &report.compiled_public_surface {
        report.rules_inspected.extend(surface.rules_inspected());
    }
    if report.compiled_ambient_calls.is_some() {
        report.rules_inspected.push(ambient_policy::RULE);
    }
    if let Some(bodies) = &report.compiled_function_bodies {
        report.rules_inspected.extend(bodies.rules_inspected());
    }
    if report.compiled_macro_dependencies.is_some() {
        report.rules_inspected.push(macro_policy::RULE);
    }
    if report.compiled_resources.is_some() {
        report.rules_inspected.push(resource_policy::RULE);
    }
    if report.compiled_imports.is_some() {
        report.rules_inspected.push(glob_policy::RULE);
    }
    if report.compiled_fallible_methods.is_some() {
        report.rules_inspected.push(fallible_policy::RULE);
    }
    if report.compiled_error_conversions.is_some() {
        report.rules_inspected.push(error_policy::RULE);
    }
    if report.compiled_serde_flows.is_some() {
        report.rules_inspected.push(serde_flow_policy::RULE);
    }
    if let Some(contracts) = &report.verified_contract_rules {
        report.rules_inspected.extend(contracts.rules());
        report.rules_inspected.sort_unstable();
        report.rules_inspected.dedup();
    }
    let mut source_digest = Sha256::new();
    for relative in paths {
        if fixtures.rust_sources().contains_key(&relative) {
            continue;
        }
        if relative.starts_with("third-party") {
            continue;
        }
        let absolute = root.join(&relative);
        let Some((package_dir, package)) = absolute
            .ancestors()
            .find_map(|directory| owners.get(directory).map(|name| (directory, name)))
        else {
            report.source_failures.push(SourceFailure {
                file: relative,
                message: "No first-party Cargo owner".to_string(),
            });
            continue;
        };
        match read_source(&absolute, targets.contains(&relative)) {
            Ok(Some(source)) => {
                let path = relative.as_os_str().as_encoded_bytes();
                source_digest.update(u64::try_from(path.len())?.to_be_bytes());
                source_digest.update(path);
                source_digest.update(Sha256::digest(source.as_bytes()));
                match inspect(
                    &source,
                    Some(&unused_lints),
                    true,
                    Some((
                        &fixtures,
                        &absolute,
                        package_dir,
                        targets.contains(&relative),
                    )),
                ) {
                    Ok(inspected) => {
                        report.files_scanned += 1;
                        report.module_layout.include_authored_source(&relative);
                        report.function_body_test_configuration.extend(
                            inspected.test_configuration.into_iter().map(|position| {
                                SourceTestConfiguration {
                                    package,
                                    file: relative.clone(),
                                    position,
                                }
                            }),
                        );
                        report
                            .findings
                            .extend(inspected.findings.into_iter().map(|finding| SourceFinding {
                                package,
                                file: relative.clone(),
                                finding,
                            }));
                        report.native_macro_candidates.extend(
                            inspected
                                .native_macro_candidates
                                .into_iter()
                                .map(|candidate| SourceNativeMacroCandidate {
                                    package,
                                    file: relative.clone(),
                                    candidate,
                                }),
                        );
                        for review in inspected.function_reviews {
                            let item = source
                                .get(review.item_byte_start..review.item_byte_end)
                                .context(
                                    "Function review coordinates escaped the authored source",
                                )?;
                            report.function_reviews.push(SourceFunctionReview {
                                package,
                                file: relative.clone(),
                                item_sha256: hex::encode(Sha256::digest(item.as_bytes())),
                                review,
                            });
                        }
                    }
                    Err(error) => report.source_failures.push(SourceFailure {
                        file: relative,
                        message: error.to_string(),
                    }),
                }
            }
            Ok(None) => report.absent_git_sources.push(relative),
            Err(error) => report.source_failures.push(SourceFailure {
                file: relative,
                message: error.to_string(),
            }),
        }
    }
    report.module_layout.classify_non_module_sources(&root)?;
    report.module_layout.finish();
    report.authored_source_sha256 = hex::encode(source_digest.finalize());
    let mut test_macros = Scope::discover(&root, &product)?;
    let native_macros = NativeMacroPolicyReport::bind(
        &root,
        &mut assembly,
        test_macros.as_mut(),
        &report.native_macro_candidates,
        &mut report.findings,
    )?;
    report.native_reviews =
        native_review::apply(&root, &mut report.findings, &native_macros.pending_items())?;
    report.compiled_native_macros = Some(native_macros);
    report.semantic_identity = assembly.identity();
    report.verified_observations = coverage::split_verified(&mut report.findings)?;
    assembly.verify_current(&root)?;
    if let Some(scope) = &test_macros {
        scope.verify_current(&root, report.semantic_identity.as_ref())?;
    }
    let decisions = function_name_decisions(&root)?;
    let names = review_function_names(&report.function_reviews, &decisions)?;
    let mut qualified_rules = assembly.qualified_fixture_rules(&root)?;
    if let Some(contracts) = &report.verified_contract_rules {
        qualified_rules.extend(contracts.rules().map(str::to_owned));
    }
    let selected = SelectedReadback::new(&root, &report, &names, qualified_rules)?;
    report.required_coverage = selected.missing_full_coverage_proofs.clone();
    if report.compiled_use_sites.is_none() {
        report.required_coverage.push("rust-use-sites-default");
    }
    if report.module_layout.compiled_test_use_sites.is_none() {
        report.required_coverage.push("rust-use-sites-tests");
    }
    if report.required_coverage.is_empty() {
        report.coverage = "complete";
    }
    let strict = matches!(
        inspection,
        Inspection::FunctionAudit {
            require_reviewed: true,
            ..
        }
    );
    match inspection {
        Inspection::Architecture { json } => {
            report.write(io::stdout().lock(), json, &selected)?;
        }
        Inspection::FunctionAudit {
            json,
            require_reviewed,
        } => {
            report.write_review(
                io::stdout().lock(),
                json,
                require_reviewed,
                names,
                &selected,
            )?;
        }
    }
    ensure!(
        report.function_body_test_configuration.is_empty(),
        "First-party Rust contains {} test configuration sites inside executable bodies",
        report.function_body_test_configuration.len()
    );
    let use_site_findings = report
        .compiled_use_sites
        .iter()
        .chain(&report.module_layout.compiled_test_use_sites)
        .map(UseSitePolicyReport::findings_count)
        .sum::<usize>();
    ensure!(
        use_site_findings == 0,
        "Rust use-site inspection has {use_site_findings} unresolved findings"
    );
    ensure!(
        report.required_coverage.is_empty(),
        "Phase-01 architecture coverage incomplete: {}",
        report.required_coverage.join(", ")
    );
    ensure!(
        !selected.has_hard_findings() && report.module_layout.findings.is_empty(),
        "Phase-01 architecture has unresolved Hard findings"
    );
    ensure!(
        !strict || !selected.has_reviews(),
        "Phase-01 has unresolved or expired rule reviews"
    );
    Ok(())
}

/// Resolve Rust's actual unused lint group from the pinned workspace compiler.
fn unused_lints(root: &Path) -> AnyhowResult<BTreeSet<String>> {
    let output = Command::new("rustc")
        .args(["-W", "help"])
        .current_dir(root)
        .output()
        .context("Read Rust's lint registry")?;
    ensure!(
        output.status.success(),
        "Rust lint registry could not be read"
    );
    let help = String::from_utf8(output.stdout).context("Read Rust's UTF-8 lint list")?;
    protected_lints(&help)
}

pub(super) fn protected_lints(help: &str) -> AnyhowResult<BTreeSet<String>> {
    let mut groups = help.lines().filter_map(|line| {
        let (name, members) = line.trim_start().split_once(char::is_whitespace)?;
        (name == "unused").then_some(members.trim())
    });
    let members = groups.next().context("Rust lint group unused is missing")?;
    ensure!(
        groups.next().is_none(),
        "Rust lint group unused is ambiguous"
    );
    let mut names: BTreeSet<_> = members
        .split(',')
        .map(|member| member.trim().replace('-', "_"))
        .collect();
    ensure!(
        names.contains("unused_imports") && names.contains("dead_code"),
        "Rust lint group unused format changed"
    );
    names.extend(["unused".into(), "warnings".into()]);
    Ok(names)
}

fn read_source(path: &Path, declared_target: bool) -> AnyhowResult<Option<String>> {
    match path.symlink_metadata() {
        Ok(stat) => {
            ensure!(stat.is_file(), "Authored source is not a regular file");
            ensure!(
                path.canonicalize()? == path,
                "Authored source uses a redirected path"
            );
            fs::read_to_string(path)
                .context("Read authored Rust source")
                .map(Some)
        }
        Err(error) if !declared_target && error.kind() == StdErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("Read authored Rust source metadata"),
    }
}

impl Report<'_> {
    fn write_review(
        &self,
        mut output: impl Write,
        json_output: bool,
        require_reviewed: bool,
        names: FunctionNameResults<'_, '_>,
        selected: &SelectedReadback,
    ) -> AnyhowResult<()> {
        let audit = FunctionAudit {
            phase: self.phase,
            scope: "function_review_audit",
            coverage: self.coverage,
            require_reviewed,
            authored_source_sha256: &self.authored_source_sha256,
            fixture_rust_inputs: self.fixture_rust_inputs,
            vendor_provenance: &self.vendor_provenance,
            required_family_reports: ["AR", "RS", "FD", "CT"],
            selected,
            verified_observations: &self.verified_observations,
            compiled_native_macros: self.compiled_native_macros.as_ref(),
            native_macro_candidates: &self.native_macro_candidates,
            source_failures: &self.source_failures,
            function_body_test_configuration: &self.function_body_test_configuration,
            rules_inspected: &self.rules_inspected,
            findings: &self.findings,
            dependency_graph: &self.dependency_graph,
            compiled_public_surface: self.compiled_public_surface.as_ref(),
            compiled_ambient_calls: self.compiled_ambient_calls.as_ref(),
            compiled_resources: self.compiled_resources.as_ref(),
            compiled_imports: self.compiled_imports.as_ref(),
            compiled_use_sites: self.compiled_use_sites.as_ref(),
            lint_inputs: &self.lint_inputs,
            unreviewed: names.unreviewed,
            approved_function_names: names.approved,
            expired_function_names: names.expired,
            authored_reviews: self
                .findings
                .iter()
                .filter(|entry| entry.finding.severity == "review")
                .collect(),
            compiled_function_bodies: self.compiled_function_bodies.as_ref(),
            compiled_macro_dependencies: self.compiled_macro_dependencies.as_ref(),
            compiled_fallible_methods: self.compiled_fallible_methods.as_ref(),
            compiled_error_conversions: self.compiled_error_conversions.as_ref(),
            verified_contract_rules: self.verified_contract_rules.as_ref(),
            compiled_serde_flows: self.compiled_serde_flows.as_ref(),
            semantic_identity: self.semantic_identity.as_ref(),
            missing_semantic_scopes: &self.missing_semantic_scopes,
            native_reviews: &self.native_reviews,
            module_layout: &self.module_layout,
            protocol_boundaries: &self.protocol_boundaries,
            public_paths: &self.public_paths,
            test_layout: &self.test_layout,
        };
        if json_output {
            serde_json::to_writer(&mut output, &audit)?;
            writeln!(output)?;
        } else {
            writeln!(
                output,
                "{} {} coverage {}, {} pending, {} approved, {} expired function-name reviews",
                audit.phase,
                audit.scope,
                audit.coverage,
                audit.unreviewed.len(),
                audit.approved_function_names.len(),
                audit.expired_function_names.len()
            )?;
            selected.write_text(&mut output)?;
            self.vendor_provenance.write_text(&mut output)?;
            self.module_layout.write_text(&mut output)?;
            self.public_paths
                .write_text("First-party public paths", &mut output)?;
            self.test_layout
                .write_text("First-party test layout", &mut output)?;
            for review in audit.unreviewed {
                review.write_text(&mut output)?;
            }
            for decision in audit.expired_function_names {
                writeln!(
                    output,
                    "{} FD001 expired {}",
                    decision.file.display(),
                    decision.item,
                )?;
            }
            for review in audit.authored_reviews {
                review.write_text(&mut output)?;
            }
            if let Some(bodies) = audit.compiled_function_bodies {
                bodies.write_text(&mut output)?;
            }
            if let Some(methods) = audit.compiled_fallible_methods {
                methods.write_text(&mut output)?;
            }
            if let Some(conversions) = audit.compiled_error_conversions {
                conversions.write_text(&mut output)?;
            }
            if let Some(flows) = audit.compiled_serde_flows {
                flows.write_text(&mut output)?;
            }
        }
        Ok(())
    }

    fn write(
        &self,
        mut output: impl Write,
        json_output: bool,
        selected: &SelectedReadback,
    ) -> AnyhowResult<()> {
        if json_output {
            serde_json::to_writer(
                &mut output,
                &ArchitectureOutput {
                    report: self,
                    selected,
                },
            )?;
            writeln!(output)?;
            return Ok(());
        }
        writeln!(
            output,
            "{} {} coverage {}",
            self.phase, self.scope, self.coverage
        )?;
        selected.write_text(&mut output)?;
        for entry in self.findings.iter().chain(&self.verified_observations) {
            entry.write_text(&mut output)?;
        }
        writeln!(
            output,
            "RS007 authored macro inputs awaiting semantic classification: {}",
            self.native_macro_candidates.len()
        )?;
        for entry in &self.source_failures {
            writeln!(output, "{}: {}", entry.file.display(), entry.message)?;
        }
        for entry in &self.function_reviews {
            entry.write_text(&mut output)?;
        }
        self.vendor_provenance.write_text(&mut output)?;
        self.module_layout.write_text(&mut output)?;
        self.dependency_graph.write_text(&mut output)?;
        if let Some(surface) = &self.compiled_public_surface {
            surface.write_text(&mut output)?;
        }
        if let Some(calls) = &self.compiled_ambient_calls {
            calls.write_text(&mut output)?;
        }
        if let Some(bodies) = &self.compiled_function_bodies {
            bodies.write_text(&mut output)?;
        }
        if let Some(macros) = &self.compiled_macro_dependencies {
            macros.write_text(&mut output)?;
        }
        if let Some(resources) = &self.compiled_resources {
            resources.write_text(&mut output)?;
        }
        if let Some(imports) = &self.compiled_imports {
            imports.write_text(&mut output)?;
        }
        if let Some(methods) = &self.compiled_fallible_methods {
            methods.write_text(&mut output)?;
        }
        if let Some(conversions) = &self.compiled_error_conversions {
            conversions.write_text(&mut output)?;
        }
        if let Some(flows) = &self.compiled_serde_flows {
            flows.write_text(&mut output)?;
        }
        self.lint_inputs.write_text(&mut output)?;
        self.public_paths
            .write_text("First-party public paths", &mut output)?;
        self.test_layout
            .write_text("First-party test layout", &mut output)?;
        match &self.protocol_boundaries {
            ProtocolBoundaries::Checked { overview } => overview.write_text(&mut output)?,
            ProtocolBoundaries::Violation {
                rule_id,
                severity,
                reason,
            } => {
                writeln!(output, "{rule_id} {severity} {reason}")?;
            }
        }
        for required in &self.required_coverage {
            writeln!(output, "Required coverage: {required}")?;
        }
        Ok(())
    }
}

impl SourceFinding<'_> {
    fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        let result = &self.finding;
        writeln!(
            output,
            "{}:{}:{} {} {} {}",
            self.file.display(),
            result.line,
            result.column + 1,
            result.rule_id,
            result.severity,
            result.reason,
        )?;
        Ok(())
    }
}

impl SourceFunctionReview<'_> {
    fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        writeln!(
            output,
            "{}:{}:{} {} {} {} ({} words)",
            self.file.display(),
            self.review.span.line,
            self.review.span.column + 1,
            self.review.rule_id,
            self.review.severity,
            self.review.name,
            self.review.words
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        inspect, inspect_imports, review_function_names, unused_lints, FunctionNameDecision,
        SourceFunctionReview,
    };
    use anyhow::{ensure, Context, Result as AnyhowResult};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
    };

    #[test]
    fn reviews_expire_on_drift() -> AnyhowResult<()> {
        let file = PathBuf::from("src/lib.rs");
        let original = "fn kept_to_describe_the_failure() -> u32 { 7 }";
        let updated = "fn kept_to_describe_the_failure() -> u32 { 8 }";
        let mut reviewed = Vec::new();
        for source in [original, updated] {
            let candidate = inspect(source, None, true, None)?
                .function_reviews
                .pop()
                .context("Expected one name review")?;
            reviewed.push(SourceFunctionReview {
                package: "fixture",
                file: file.clone(),
                item_sha256: hex::encode(Sha256::digest(
                    &source.as_bytes()[candidate.item_byte_start..candidate.item_byte_end],
                )),
                review: candidate,
            });
        }
        let decision = [FunctionNameDecision {
            package: "fixture".into(),
            file,
            module: Vec::new(),
            kind: "free_function".into(),
            item: "kept_to_describe_the_failure".into(),
            source_sha256: reviewed[0].item_sha256.clone(),
            reason: "The failure scenario identifies the source of the regression.".into(),
        }];
        let matched = review_function_names(&reviewed[..1], &decision)?;
        assert_eq!(matched.approved.len(), 1);
        assert!(matched.unreviewed.is_empty() && matched.expired.is_empty());
        let stale = review_function_names(&reviewed[1..], &decision)?;
        assert_eq!(stale.unreviewed.len(), 1);
        assert_eq!(stale.expired.len(), 1);
        assert!(stale.approved.is_empty());
        let removed = review_function_names(&[], &decision)?;
        assert_eq!(removed.expired.len(), 1);
        Ok(())
    }

    #[test]
    fn function_names_bind_exact_items() -> AnyhowResult<()> {
        let source = include_str!("../../../tests/fixtures/policy/FD001/names/source.rs");
        let expected = include_str!("../../../tests/fixtures/policy/FD001/names/expected.json");
        let expected: Vec<(String, String, usize, String)> = serde_json::from_str(expected)?;
        let result = inspect(source, None, true, None)?;
        assert_eq!(result.function_reviews.len(), expected.len());
        for (candidate, (kind, name, words, body)) in result.function_reviews.iter().zip(&expected)
        {
            assert_eq!(candidate.rule_id, "FD001");
            assert_eq!(candidate.severity, "review");
            assert_eq!(candidate.kind, kind);
            assert_eq!(candidate.name, *name);
            assert_eq!(candidate.words, *words);
            let identifier = &source[candidate.span.byte_start..candidate.span.byte_end];
            assert_eq!(identifier.trim_start_matches("r#"), name);
            let item = &source[candidate.item_byte_start..candidate.item_byte_end];
            assert!(item.contains(body) && item.contains(name), "{item}");
        }
        let update = source.replace("\n    5\n", "\n    7\n");
        let previous = &result.function_reviews[0];
        let actual = inspect(&update, None, true, None)?;
        let updated = &actual.function_reviews[0];
        assert_eq!(previous.name, updated.name);
        assert_ne!(
            Sha256::digest(&source.as_bytes()[previous.item_byte_start..previous.item_byte_end]),
            Sha256::digest(&update.as_bytes()[updated.item_byte_start..updated.item_byte_end])
        );
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("source.rs"), source)?;
        fs::write(
            directory.path().join("Cargo.toml"),
            "[workspace]\n[package]\nname = \"function-name-fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[lib]\npath = \"source.rs\"\n",
        )?;
        let output = Command::new("cargo")
            .args(["check", "--offline"])
            .current_dir(directory.path())
            .env("CARGO_TARGET_DIR", directory.path().join("target"))
            .output()?;
        ensure!(
            output.status.success(),
            "Function fixture failed to compile: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn independent_rule_fixtures_report_exact_positions() -> AnyhowResult<()> {
        let unused_lints = unused_lints(Path::new(env!("CARGO_MANIFEST_DIR")))?;
        let fixtures = [
            (
                "accepted_visibility",
                include_str!("../../../tests/fixtures/policy/AR005/accepted/source.rs"),
                include_str!("../../../tests/fixtures/policy/AR005/accepted/expected.json"),
            ),
            (
                "rejected_visibility",
                include_str!("../../../tests/fixtures/policy/AR005/rejected/source.rs"),
                include_str!("../../../tests/fixtures/policy/AR005/rejected/expected.json"),
            ),
            (
                "accepted_header",
                include_str!("../../../tests/fixtures/policy/RS001/accepted/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS001/accepted/expected.json"),
            ),
            (
                "rejected_header",
                include_str!("../../../tests/fixtures/policy/RS001/rejected/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS001/rejected/expected.json"),
            ),
            (
                "accepted_scope",
                include_str!("../../../tests/fixtures/policy/RS002/accepted/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS002/accepted/expected.json"),
            ),
            (
                "rejected_scope",
                include_str!("../../../tests/fixtures/policy/RS002/rejected/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS002/rejected/expected.json"),
            ),
            (
                "accepted_alias",
                include_str!("../../../tests/fixtures/policy/RS004/accepted/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS004/accepted/expected.json"),
            ),
            (
                "rejected_alias",
                include_str!("../../../tests/fixtures/policy/RS004/rejected/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS004/rejected/expected.json"),
            ),
            (
                "accepted_lints",
                include_str!("../../../tests/fixtures/policy/RS006/accepted/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS006/accepted/expected.json"),
            ),
            (
                "rejected_lints",
                include_str!("../../../tests/fixtures/policy/RS006/rejected/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS006/rejected/expected.json"),
            ),
            (
                "accepted_native",
                include_str!("../../../tests/fixtures/policy/RS007/accepted/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS007/accepted/expected.json"),
            ),
            (
                "rejected_native",
                include_str!("../../../tests/fixtures/policy/RS007/rejected/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS007/rejected/expected.json"),
            ),
            (
                "accepted_inline",
                include_str!("../../../tests/fixtures/policy/RS008/accepted/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS008/accepted/expected.json"),
            ),
            (
                "rejected_inline",
                include_str!("../../../tests/fixtures/policy/RS008/rejected/source.rs"),
                include_str!("../../../tests/fixtures/policy/RS008/rejected/expected.json"),
            ),
        ];

        let directory = tempfile::tempdir()?;
        let mut manifest = String::from(
            "[workspace]\n[package]\nname = \"authored-fixtures\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[lib]\npath = \"accepted_visibility.rs\"\n",
        );
        for (name, source, expected) in fixtures {
            fs::write(directory.path().join(format!("{name}.rs")), source)?;
            if name != "accepted_visibility" {
                manifest.push_str(&format!(
                    "[[example]]\nname = \"{name}\"\npath = \"{name}.rs\"\ncrate-type = [\"lib\"]\ntest = true\n"
                ));
            }
            let parsed = inspect(source, Some(&unused_lints), false, None)?;
            let actual = parsed
                .findings
                .iter()
                .map(|entry| {
                    let token = source
                        .get(entry.byte_start..entry.byte_end)
                        .context("Reported span escaped its UTF-8 source")?;
                    let mut summary = json!({
                        "rule_id": entry.rule_id,
                        "severity": entry.severity,
                        "line": entry.line,
                        "column": entry.column,
                        "module": entry.module,
                        "token": token,
                    });
                    if let Some(related) = &entry.related {
                        let token = source
                            .get(related.byte_start..related.byte_end)
                            .context("Related span escaped its UTF-8 source")?;
                        summary["related"] =
                            json!({"line": related.line, "column": related.column, "token": token});
                    }
                    Ok(summary)
                })
                .collect::<AnyhowResult<Vec<Value>>>()?;
            assert_eq!(
                json!({"findings": actual}),
                serde_json::from_str::<Value>(expected)?
            );
        }
        fs::write(directory.path().join("Cargo.toml"), manifest)?;
        for args in [
            &["generate-lockfile", "--offline"][..],
            &["check", "--locked", "--offline", "--all-targets"][..],
        ] {
            let output = Command::new("cargo")
                .args(args)
                .current_dir(directory.path())
                .env("CARGO_TARGET_DIR", directory.path().join("target"))
                .output()?;
            ensure!(
                output.status.success(),
                "Authored fixture did not compile: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    #[test]
    fn positions_include_shebang_bom_unicode_and_crlf() -> AnyhowResult<()> {
        let source =
            "\u{feff}#!/usr/bin/env rustx\r\nmod 模块 { pub(crate) use std::mem::size_of; }\r\n";
        let findings = inspect_imports(source)?;
        let [finding] = findings.as_slice() else {
            return Err(anyhow::anyhow!("Expected one authored forwarding import"));
        };
        assert_eq!(
            source.get(finding.byte_start..finding.byte_end),
            Some("pub")
        );
        assert_eq!(finding.line, 2);
        assert_eq!(finding.column, 9);
        assert_eq!(&finding.module, &["模块"]);
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn native_tokens_keep_their_innermost_item_span() -> AnyhowResult<()> {
    let source = r#"
mod sample {
    unsafe trait Contract {}
    struct Value;
    unsafe impl Contract for Value {}
    impl Value {
        unsafe fn read(pointer: *const u8) -> u8 {
            unsafe { pointer.read() }
        }
    }
}
"#;
    let findings = inspect_imports(source)?;
    let owners = findings
        .into_iter()
        .filter(|site| site.rule_id == NATIVE_SAFETY)
        .map(|site| {
            let owner = site.native_item.context("native site has no item")?;
            ensure!(
                owner.byte_start <= site.byte_start && site.byte_end <= owner.byte_end,
                "native item does not contain the reported token"
            );
            source
                .get(owner.byte_start..owner.byte_end)
                .context("native item escaped the original file")
        })
        .collect::<AnyhowResult<Vec<_>>>()?;

    assert_eq!(owners.len(), 4);
    assert!(owners[0].starts_with("unsafe trait Contract"));
    assert!(owners[1].starts_with("unsafe impl Contract"));
    assert!(owners[2].starts_with("unsafe fn read"));
    assert_eq!(owners[3], owners[2]);
    Ok(())
}
