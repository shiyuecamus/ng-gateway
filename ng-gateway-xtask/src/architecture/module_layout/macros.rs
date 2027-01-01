//! Report layout observations from selected same-source default macro expansions.

use super::{
    super::{
        semantic_layout::{NATIVE_ROOT, OBSERVER},
        semantic_receipt::{Assembly, Receipt, Span},
        workspace::Workspace,
    },
    Finding,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Result as StdResult, Write},
    path::{Path, PathBuf},
};

const CALLER_CONTEXT_SCOPE: &str = "layout-caller-contexts.json";
#[derive(Clone, Copy)]
pub(super) enum LayoutContext {
    Tests,
    Measurement,
}

impl LayoutContext {
    fn verify(self, root: &Path, file: &Path, consumer: &CrateContext) -> AnyhowResult<()> {
        let flags = &consumer.cfg_flags;
        let test = flags.iter().any(|flag| flag == "test");
        let measured = flags.iter().any(|flag| flag == "ng_measurement");
        let accepted = match self {
            Self::Tests => test && !measured && file != Path::new(OBSERVER),
            Self::Measurement => {
                measured
                    && !test
                    && file == Path::new(OBSERVER)
                    && consumer.crate_root == root.join(NATIVE_ROOT)
                    && consumer
                        .segments
                        .as_deref()
                        .is_some_and(|path| path == ["collection_observation"])
            }
        };
        ensure!(
            accepted,
            "Wrong macro compilation context for {}",
            file.display()
        );
        Ok(())
    }
}

const SCOPES: &[&str] = &[
    "module-layout-factories.json",
    "layout-json-object.json",
    "layout-downcast.json",
    "layout-quota-payloads.json",
    "layout-emitted-derives.json",
    "layout-production-macros.json",
];

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Query {
    ExpandedMacro { span: Span, expansions: Vec<Branch> },
    CrateModuleLayouts { crates: Vec<CrateContext> },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ContextQuery {
    ModuleContexts { contexts: Vec<CrateContext> },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum TestQuery {
    ModuleContexts { contexts: Vec<CrateContext> },
    ExpandedMacro { span: Span, expansions: Vec<Branch> },
}

#[derive(Clone, Deserialize, Serialize)]
struct CrateContext {
    crate_root: PathBuf,
    crate_name: Option<String>,
    edition: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    segments: Option<Vec<String>>,
    cfg_flags: Vec<String>,
    cfg_values: BTreeMap<String, Vec<String>>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    cargo_consumer: Option<CargoConsumer>,
}

#[derive(Clone, Serialize)]
struct CargoConsumer {
    package: String,
    package_id: String,
    target_name: String,
    target_kind: Vec<String>,
    crate_types: Vec<String>,
}

struct CallerContexts {
    receipt_sha256: String,
    files: BTreeMap<PathBuf, CrateContext>,
}

#[derive(Deserialize, Serialize)]
struct Branch {
    parent_expansion: Option<usize>,
    invocation: Span,
    #[serde(skip_serializing_if = "Option::is_none")]
    derive_slot: Option<usize>,
    definition: String,
    crate_root: PathBuf,
    definition_source: Option<SourceSite>,
    output_bytes: usize,
    module_layout: Layout,
}

#[derive(Deserialize, Serialize)]
struct SourceSite {
    path: PathBuf,
    span: Span,
}

#[derive(Deserialize, Serialize)]
struct Layout {
    external_declarations: Vec<Site>,
    include_candidates: Vec<Site>,
    unexpanded_derives: Vec<Site>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    emitted_derives: Vec<EmittedDerive>,
}

#[derive(Deserialize, Serialize)]
struct EmittedDerive {
    span: Span,
    outcomes: Vec<DeriveOutcome>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum DeriveOutcome {
    ExpandedCustom {
        slot: usize,
    },
    BuiltinWithoutSyntax {
        slot: usize,
        name: String,
        crate_root: PathBuf,
    },
    Unsupported {
        slot: Option<usize>,
        reason: String,
    },
}

#[derive(Deserialize, Serialize)]
struct Site {
    name: String,
    span: Span,
    origin: Option<SourceSite>,
}

#[derive(Serialize)]
struct Expansion {
    callee: Span,
    callee_line: usize,
    matched_authored_deferred_line: Option<usize>,
    branches: Vec<Branch>,
}

#[derive(Serialize)]
struct SourceReport {
    file: PathBuf,
    workspace_package: String,
    consumer_contexts: Option<Vec<CrateContext>>,
    expansions: Vec<Expansion>,
}

#[derive(Serialize)]
struct ScopeReport {
    name: &'static str,
    receipt_sha256: String,
    sources: Vec<SourceReport>,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    scopes: Vec<ScopeReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller_contexts_receipt_sha256: Option<String>,
}

/// Coverage of the authored macro sites in the compiled default context.
#[derive(Default, Serialize)]
pub(super) struct DefaultCoverage {
    observed: usize,
    resolved: usize,
    needs_expansion: usize,
    unobserved: usize,
}

impl Report {
    /// A shared test provider and a measured-only provider require different compiler evidence.
    pub(super) fn read_layout(
        root: &Path,
        workspace: &Workspace,
        assembly: &mut Assembly,
        deferred: &[Finding],
        context: LayoutContext,
    ) -> AnyhowResult<Self> {
        let (name, scope) = match context {
            LayoutContext::Tests => (
                "layout-in-tests.json",
                "selected_release_test_macro_expansions",
            ),
            LayoutContext::Measurement => (
                "layout-in-measurement.json",
                "selected_measurement_macro_expansions",
            ),
        };
        let receipt = Receipt::<TestQuery>::read(root, name, assembly)?
            .with_context(|| format!("Missing macro layout scope {name}"))?;
        if matches!(context, LayoutContext::Measurement) {
            receipt.require_source(Path::new(NATIVE_ROOT))?;
            ensure!(receipt.files.len() == 1, "Expected one native observer");
        }
        receipt.require_source(Path::new("ng-gateway-xtask/semantic/src/expansions.rs"))?;
        let mut sources = Vec::new();
        for file in receipt.files {
            let path = root.join(&file.file);
            let package = workspace
                .source_owner(&path)
                .context("Layout macro has no Cargo owner")?;
            let raw = fs::read(path)?;
            let mut queries = file.results.into_iter();
            let Some(TestQuery::ModuleContexts { contexts }) = queries.next() else {
                anyhow::bail!(
                    "Macro evidence lacks its compiled consumer: {}",
                    file.file.display()
                );
            };
            let [consumer] = contexts.as_slice() else {
                anyhow::bail!("Ambiguous compiled macro consumer: {}", file.file.display());
            };
            context.verify(root, &file.file, consumer)?;
            ensure!(
                package.targets.iter().any(|target| {
                    target.src_path == consumer.crate_root && target.edition == consumer.edition
                }),
                "Macro consumer disagrees with Cargo for {}",
                file.file.display()
            );
            let mut seen = BTreeSet::new();
            let mut expanded = Vec::new();
            for query in queries {
                let TestQuery::ExpandedMacro { span, expansions } = query else {
                    anyhow::bail!("Unexpected additional context query");
                };
                ensure!(seen.insert(span), "Repeated macro layout span");
                expanded.push(Expansion::inspect(
                    &raw, &file.file, span, expansions, deferred,
                )?);
            }
            ensure!(
                !expanded.is_empty()
                    && expanded
                        .iter()
                        .all(|site| site.matched_authored_deferred_line.is_some()),
                "Macro evidence does not bind current authored sites"
            );
            sources.push(SourceReport {
                file: file.file,
                workspace_package: package.name.clone(),
                consumer_contexts: Some(contexts),
                expansions: expanded,
            });
        }
        Ok(Self {
            scope,
            scopes: vec![ScopeReport {
                name,
                receipt_sha256: receipt.sha256,
                sources,
            }],
            caller_contexts_receipt_sha256: None,
        })
    }

    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        assembly: &mut Assembly,
        deferred: &[Finding],
    ) -> AnyhowResult<Option<Self>> {
        let caller_contexts = CallerContexts::read(root, workspace, assembly)?;
        let mut used_contexts = BTreeSet::new();
        let mut report = Self {
            scope: "selected_default_macro_expansion_observations",
            scopes: Vec::new(),
            caller_contexts_receipt_sha256: caller_contexts
                .as_ref()
                .map(|info| info.receipt_sha256.clone()),
        };
        for &name in SCOPES {
            let Some(receipt) = Receipt::<Query>::read_optional(root, name, assembly)? else {
                continue;
            };
            ensure!(
                assembly.contains_source(Path::new("ng-gateway-xtask/semantic/src/expansions.rs")),
                "Macro layout expansion implementation is not bound by the captured workspace"
            );
            let mut scope = ScopeReport {
                name,
                receipt_sha256: receipt.sha256,
                sources: Vec::new(),
            };
            for file in receipt.files {
                let path = root.join(&file.file);
                let package = workspace
                    .source_owner(&path)
                    .context("Macro layout source has no workspace package")?;
                let raw = fs::read(&path)?;
                let mut source = SourceReport {
                    file: file.file,
                    workspace_package: package.name.clone(),
                    consumer_contexts: None,
                    expansions: Vec::new(),
                };
                let mut seen = BTreeSet::new();
                for query in file.results {
                    match query {
                        Query::ExpandedMacro { span, expansions } => {
                            ensure!(seen.insert(span), "Repeated macro layout caller span");
                            source.expansions.push(Expansion::inspect(
                                &raw,
                                &source.file,
                                span,
                                expansions,
                                deferred,
                            )?);
                        }
                        Query::CrateModuleLayouts { crates } => {
                            ensure!(
                                source.consumer_contexts.is_none()
                                    && !crates.is_empty()
                                    && package.targets.iter().any(|target| target.src_path == path)
                                    && crates.iter().all(|krate| krate.crate_root == path),
                                "Macro layout does not bind an actual Cargo consumer root"
                            );
                            source.consumer_contexts = Some(crates);
                        }
                    }
                }
                ensure!(
                    !source.expansions.is_empty(),
                    "No actual macro expansions in selected layout source"
                );
                if let Some(context) = caller_contexts
                    .as_ref()
                    .and_then(|info| info.files.get(&source.file))
                {
                    ensure!(
                        source.consumer_contexts.is_none(),
                        "Repeated macro consumer evidence for {}",
                        source.file.display()
                    );
                    used_contexts.insert(source.file.clone());
                    source.consumer_contexts = Some(vec![context.clone()]);
                }
                scope.sources.push(source);
            }
            report.scopes.push(scope);
        }
        if let Some(info) = caller_contexts {
            ensure!(
                used_contexts.len() == info.files.len(),
                "Caller context scope contains a file outside the selected macro results"
            );
        }
        Ok((!report.scopes.is_empty()).then_some(report))
    }

    pub(super) fn checked_sites(&self, core: &Path) -> BTreeMap<(&Path, usize), bool> {
        let mut checked = BTreeMap::new();
        for source in self.scopes.iter().flat_map(|scope| &scope.sources) {
            if source.consumer_contexts.is_none() {
                continue;
            }
            for expansion in &source.expansions {
                if let Some(line) = expansion.matched_authored_deferred_line {
                    let resolved = expansion.branches.iter().all(|branch| {
                        let layout = &branch.module_layout;
                        layout.external_declarations.is_empty()
                            && layout.include_candidates.is_empty()
                            && layout.unexpanded_derives.iter().all(|site| {
                                layout.emitted_derives.iter().any(|derive| {
                                    derive.span == site.span
                                        && derive
                                            .outcomes
                                            .iter()
                                            .all(|outcome| outcome.proves_layout(core))
                                })
                            })
                    });
                    checked
                        .entry((source.file.as_path(), line))
                        .and_modify(|previous| *previous &= resolved)
                        .or_insert(resolved);
                }
            }
        }
        checked
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> StdResult<()> {
        for scope in &self.scopes {
            for source in &scope.sources {
                for expansion in &source.expansions {
                    let (external, includes, derives) =
                        expansion
                            .branches
                            .iter()
                            .fold((0, 0, 0), |(a, b, c), branch| {
                                (
                                    a + branch.module_layout.external_declarations.len(),
                                    b + branch.module_layout.include_candidates.len(),
                                    c + branch.module_layout.unexpanded_derives.len(),
                                )
                            });
                    writeln!(output, "{}:{} compiled {} macro layout: {external} external declarations, {includes} include candidates, {derives} unexpanded derives",
                        source.file.display(), expansion.callee_line, scope.name)?;
                }
            }
        }
        Ok(())
    }
}

impl DefaultCoverage {
    pub(super) fn from_sites(
        deferred: &[Finding],
        checked: &BTreeMap<(&Path, usize), bool>,
    ) -> Self {
        let mut coverage = Self::default();
        for finding in deferred
            .iter()
            .filter(|finding| finding.kind == "macro_items_require_expansion")
        {
            match checked.get(&(finding.source.as_path(), finding.line)) {
                Some(true) => {
                    coverage.observed += 1;
                    coverage.resolved += 1;
                }
                Some(false) => {
                    coverage.observed += 1;
                    coverage.needs_expansion += 1;
                }
                None => coverage.unobserved += 1,
            }
        }
        coverage
    }

    pub(super) fn write_text(&self, context: &str, mut output: impl Write) -> StdResult<()> {
        writeln!(
            output,
            "{context} macro layout: {} observed, {} resolved, {} needing further expansion, {} without an observation in this context",
            self.observed, self.resolved, self.needs_expansion, self.unobserved,
        )
    }
}

impl CallerContexts {
    /// Read only contexts from the same optional default semantic run as the macro queries.
    fn read(
        root: &Path,
        workspace: &Workspace,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        let Some(receipt) =
            Receipt::<ContextQuery>::read_optional(root, CALLER_CONTEXT_SCOPE, assembly)?
        else {
            return Ok(None);
        };
        let mut report = Self {
            receipt_sha256: receipt.sha256,
            files: BTreeMap::new(),
        };
        for file in receipt.files {
            let [ContextQuery::ModuleContexts { contexts }] = file.results.as_slice() else {
                anyhow::bail!("Macro caller evidence requires one module-context query per source");
            };
            let [context] = contexts.as_slice() else {
                anyhow::bail!(
                    "Macro caller evidence requires one actual consumer context for {}",
                    file.file.display()
                );
            };
            let mut context = (*context).clone();
            let segments = context
                .segments
                .as_ref()
                .context("Macro caller module path is absent")?;
            let relative_root = context
                .crate_root
                .strip_prefix(root)
                .context("Macro caller root escaped the current workspace")?;
            ensure!(
                assembly.contains_source(relative_root)
                    && (segments.is_empty() == (relative_root == file.file.as_path()))
                    && segments.iter().all(|segment| !segment.is_empty()),
                "Macro caller module role does not match its captured root and source"
            );
            let mut matched = workspace
                .first_party()
                .flat_map(|package| package.targets.iter().map(move |target| (package, target)))
                .filter(|(_, target)| target.src_path == context.crate_root);
            let (package, target) = matched
                .next()
                .context("Macro caller has no first-party Cargo target")?;
            ensure!(
                matched.next().is_none()
                    && !target.name.is_empty()
                    && target.edition == context.edition
                    && !target.kind.is_empty()
                    && !target.crate_types.is_empty(),
                "Macro caller target is ambiguous or differs from its compiler context"
            );
            let relative_manifest = package
                .manifest_path
                .strip_prefix(root)
                .context("Macro consumer manifest escaped the workspace")?;
            ensure!(
                assembly.contains_source(relative_manifest),
                "Macro consumer Cargo manifest is not bound by the captured source"
            );
            ensure!(
                context
                    .cfg_values
                    .get("target_arch")
                    .is_some_and(|values| values.len() == 1 && !values[0].is_empty())
                    && context
                        .cfg_values
                        .get("target_os")
                        .is_some_and(|values| values.len() == 1 && !values[0].is_empty())
                    && (!context.cfg_flags.iter().any(|flag| flag == "test")
                        || target.kind.iter().any(|kind| kind == "test")),
                "Default macro scope has an incomplete or incompatible consumer cfg identity"
            );
            context.cargo_consumer = Some(CargoConsumer {
                package: package.name.clone(),
                package_id: package.id.clone(),
                target_name: target.name.clone(),
                target_kind: target.kind.clone(),
                crate_types: target.crate_types.clone(),
            });
            ensure!(
                report.files.insert(file.file, context).is_none(),
                "Repeated macro caller context source"
            );
        }
        Ok(Some(report))
    }
}

/// The SDK test and the test-support allocator compile a single physical macro.
/// The Cargo profile verifier also checks the exact two consumers from rustc dep-info.
fn authored_occurrence(
    file: &Path,
    invocation_line: usize,
    callee_line: usize,
    deferred: &[Finding],
) -> AnyhowResult<Option<usize>> {
    let mut site = None;
    let mut consumers = BTreeSet::new();
    for row in deferred.iter().filter(|row| {
        row.source == file
            && row.kind == "macro_items_require_expansion"
            && (invocation_line..=callee_line).contains(&row.line)
    }) {
        ensure!(
            site.is_none_or(|line| line == row.line) && consumers.insert(row.package.as_str()),
            "Ambiguous macro occurrence in {} at line {}",
            file.display(),
            row.line
        );
        site = Some(row.line);
    }
    if consumers.len() > 1 {
        ensure!(
            file == Path::new("ng-gateway-sdk/src/measurement.rs")
                && consumers == BTreeSet::from(["ng-gateway-sdk", "ng-gateway-test-support"]),
            "Macro occurrence has unchecked consumers in {}",
            file.display()
        );
    }
    Ok(site)
}

impl Expansion {
    fn inspect(
        raw: &[u8],
        file: &Path,
        callee: Span,
        branches: Vec<Branch>,
        deferred: &[Finding],
    ) -> AnyhowResult<Self> {
        let tail = raw
            .get(callee.end..)
            .context("Macro layout caller span is out of range")?;
        ensure!(
            valid_span(callee, raw.len())
                && tail.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'!'),
            "Macro layout caller does not identify a bang invocation"
        );
        let first = branches
            .first()
            .context("Missing macro layout expansion root")?;
        ensure!(
            first.parent_expansion.is_none()
                && valid_span(first.invocation, raw.len())
                && first.invocation.start <= callee.start
                && callee.end <= first.invocation.end,
            "Macro layout expansion is not rooted at the requested caller"
        );
        let mut actual_derives = BTreeSet::new();
        let mut declared_derives = BTreeSet::new();
        for (index, branch) in branches.iter().enumerate() {
            if let Some(slot) = branch.derive_slot {
                let parent = branch
                    .parent_expansion
                    .context("Emitted derive has no parent")?;
                ensure!(
                    actual_derives.insert((parent, branch.invocation, slot)),
                    "Repeated emitted derive slot branch"
                );
            }
            if index > 0 {
                let parent = branch
                    .parent_expansion
                    .context("Nested macro layout branch has no parent")?;
                ensure!(
                    parent < index && valid_span(branch.invocation, branches[parent].output_bytes),
                    "Nested macro layout coordinates are outside the parent output"
                );
            }
            let mut emitted = BTreeSet::new();
            for attribute in &branch.module_layout.emitted_derives {
                ensure!(
                    valid_span(attribute.span, branch.output_bytes)
                        && emitted.insert(attribute.span),
                    "Invalid or repeated emitted derive attribute span"
                );
                if attribute.verify(index, &mut declared_derives)? {
                    ensure!(
                        branch
                            .module_layout
                            .unexpanded_derives
                            .iter()
                            .filter(|site| site.span == attribute.span)
                            .count()
                            == 1,
                        "Unexpanded derive outcome lost its layout marker"
                    );
                } else {
                    ensure!(
                        branch
                            .module_layout
                            .unexpanded_derives
                            .iter()
                            .all(|site| site.span != attribute.span),
                        "Completely expanded derive unexpectedly has a pending marker"
                    );
                }
            }
            for site in branch
                .module_layout
                .external_declarations
                .iter()
                .chain(&branch.module_layout.include_candidates)
                .chain(&branch.module_layout.unexpanded_derives)
            {
                ensure!(
                    !site.name.is_empty() && valid_span(site.span, branch.output_bytes),
                    "Macro layout site is outside the expansion bytes"
                );
            }
        }
        ensure!(
            actual_derives == declared_derives,
            "Emitted derive outcomes differ from the actual child branches"
        );
        let line = |offset| raw[..offset].iter().filter(|&&byte| byte == b'\n').count() + 1;
        let callee_line = line(callee.start);
        let invocation_line = line(first.invocation.start);
        let matched_authored_deferred_line =
            authored_occurrence(file, invocation_line, callee_line, deferred)?;
        Ok(Self {
            callee,
            callee_line,
            matched_authored_deferred_line,
            branches,
        })
    }
}

impl EmittedDerive {
    /// Require one actual child branch for each successfully expanded custom derive slot.
    fn verify(
        &self,
        parent: usize,
        children: &mut BTreeSet<(usize, Span, usize)>,
    ) -> AnyhowResult<bool> {
        ensure!(
            !self.outcomes.is_empty(),
            "Emitted derive has no slot outcomes"
        );
        let mut pending = false;
        for (index, outcome) in self.outcomes.iter().enumerate() {
            match outcome {
                DeriveOutcome::ExpandedCustom { slot } => ensure!(
                    *slot == index && children.insert((parent, self.span, *slot)),
                    "Invalid expanded custom derive slot"
                ),
                DeriveOutcome::BuiltinWithoutSyntax {
                    slot,
                    name,
                    crate_root,
                } => {
                    ensure!(
                        *slot == index && !name.is_empty() && crate_root.is_absolute(),
                        "Invalid resolved builtin derive slot"
                    );
                    pending = true;
                }
                DeriveOutcome::Unsupported { slot, reason } => {
                    ensure!(
                        slot.map_or(self.outcomes.len() == 1, |slot| slot == index)
                            && !reason.is_empty(),
                        "Invalid unsupported derive slot"
                    );
                    pending = true;
                }
            }
        }
        Ok(pending)
    }
}

impl DeriveOutcome {
    fn proves_layout(&self, core: &Path) -> bool {
        match self {
            // The reader already matched the corresponding child branch.
            Self::ExpandedCustom { .. } => true,
            // The standard built-in derives emit trait implementations. The real
            // compiler resolves these slots without a source-bearing macro expansion.
            Self::BuiltinWithoutSyntax {
                name, crate_root, ..
            } => {
                crate_root == core
                    && matches!(
                        name.as_str(),
                        "Clone"
                            | "Copy"
                            | "Debug"
                            | "Default"
                            | "Eq"
                            | "Hash"
                            | "Ord"
                            | "PartialEq"
                            | "PartialOrd"
                    )
            }
            Self::Unsupported { .. } => false,
        }
    }
}

fn valid_span(span: Span, end: usize) -> bool {
    span.start < span.end && span.end <= end
}

#[cfg(test)]
mod tests {
    use super::{
        authored_occurrence, CrateContext, DeriveOutcome, Finding, LayoutContext,
        CALLER_CONTEXT_SCOPE, NATIVE_ROOT, OBSERVER, SCOPES,
    };
    use crate::{architecture::semantic_queries::REGISTRY, verify::discovery, workspace_root};
    use anyhow::{Context, Result as AnyhowResult};
    use std::{
        collections::BTreeSet,
        path::{Path, PathBuf},
    };

    /// Detect orphaned callers before the full compiler evidence run.
    #[test]
    fn registered_callers_match_the_selected_layout_expansions() -> AnyhowResult<()> {
        let root = workspace_root()?;
        let inventory = discovery::registered(&root, &root.join(REGISTRY))?;
        let scopes = inventory["scopes"]
            .as_object()
            .context("Missing layout scopes")?;
        let mut expanded = BTreeSet::new();
        for scope in SCOPES {
            // The analyzer also emits derived scopes with no static selectors.
            let Some(selection) = scopes.get(scope.trim_end_matches(".json")) else {
                continue;
            };
            for file in selection["files"]
                .as_array()
                .context("Missing layout files")?
            {
                expanded.insert(file["file"].as_str().context("Missing expansion path")?);
            }
        }
        let callers = scopes[CALLER_CONTEXT_SCOPE.trim_end_matches(".json")]["files"]
            .as_array()
            .context("Missing macro callers")?
            .iter()
            .map(|file| file["file"].as_str().context("Missing caller path"))
            .collect::<AnyhowResult<BTreeSet<_>>>()?;
        assert!(!expanded.is_empty());
        assert_eq!(callers, expanded);
        Ok(())
    }

    #[test]
    fn shared_allocator_has_one_macro_site_and_two_independent_consumers() {
        let file = Path::new("ng-gateway-sdk/src/measurement.rs");
        let item = |owner: &str, line| Finding {
            kind: "macro_items_require_expansion",
            package: owner.to_owned(),
            line,
            source: file.into(),
            expected: None,
            detail: String::new(),
        };
        let sdk = "ng-gateway-sdk";
        let support = "ng-gateway-test-support";
        assert!(matches!(
            authored_occurrence(file, 12, 12, &[item(sdk, 12), item(support, 12)]),
            Ok(Some(12))
        ));
        for invalid in [item(sdk, 12), item(support, 13), item("unrelated", 12)] {
            assert!(authored_occurrence(file, 12, 13, &[item(sdk, 12), invalid]).is_err());
        }
    }

    #[test]
    fn native_observation_requires_its_own_measurement_graph() -> AnyhowResult<()> {
        let root = Path::new("/workspace");
        let file = Path::new(OBSERVER);
        let context: CrateContext = serde_json::from_value(serde_json::json!({
            "crate_root":root.join(NATIVE_ROOT), "edition":"2021",
            "segments":["collection_observation"], "cfg_flags":["ng_measurement"], "cfg_values":{}
        }))?;
        LayoutContext::Measurement.verify(root, file, &context)?;
        assert!(LayoutContext::Tests.verify(root, file, &context).is_err());
        assert!(LayoutContext::Measurement
            .verify(root, Path::new("other.rs"), &context)
            .is_err());
        for flags in [vec![], vec!["test"], vec!["test", "ng_measurement"]] {
            let mut other = context.clone();
            other.cfg_flags = flags.into_iter().map(str::to_owned).collect();
            assert!(LayoutContext::Measurement
                .verify(root, file, &other)
                .is_err());
            assert!(LayoutContext::Tests.verify(root, file, &other).is_err());
        }
        let mut other = context.clone();
        other.crate_root = root.join("other/src/lib.rs");
        assert!(LayoutContext::Measurement
            .verify(root, file, &other)
            .is_err());
        other = context;
        other.segments = Some(vec!["unrelated".into()]);
        assert!(LayoutContext::Measurement
            .verify(root, file, &other)
            .is_err());
        Ok(())
    }

    #[test]
    fn builtin_source_matters() {
        let core = Path::new("/toolchain/core/src/lib.rs");
        let builtin = DeriveOutcome::BuiltinWithoutSyntax {
            slot: 0,
            name: "Debug".into(),
            crate_root: core.into(),
        };
        assert!(builtin.proves_layout(core));
        assert!(!builtin.proves_layout(Path::new("/other/core/src/lib.rs")));
        let unrelated = DeriveOutcome::BuiltinWithoutSyntax {
            slot: 0,
            name: "FileModules".into(),
            crate_root: PathBuf::from(core),
        };
        assert!(!unrelated.proves_layout(core));
    }
}
