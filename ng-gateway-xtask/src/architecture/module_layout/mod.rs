//! Resolve authored module files from declared Cargo entrypoints.

use crate::architecture::{
    module_layout::{
        compiled::Report as CompiledReport,
        generated::SdkLayout,
        macros::{DefaultCoverage, Report as MacrosReport},
        target_guards::InactiveMacro,
    },
    use_site_policy::Report as UseSitePolicyReport,
};
mod compiled;
mod generated;
mod macros;
#[cfg(test)]
mod qualification;
mod target_guards;

use super::{
    semantic_receipt::{standard_library_source, Assembly},
    workspace::Workspace,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    path::{Path, PathBuf},
    process::Command,
};
use syn::{
    ext::IdentExt, punctuated::Punctuated, spanned::Spanned, Attribute, Expr, Item, ItemMacro,
    ItemMod, Lit, LitStr, Meta, Token,
};

const TEST_LAYOUT_ENV: &str = "NG_GATEWAY_P01_TEST_LAYOUT_EVIDENCE";
const CARGO_PROFILE_ENV: &str = "NG_GATEWAY_P01_CARGO_PROFILE_EVIDENCE";
const CARGO_PROFILES: [&str; 4] = [
    "workspace_default",
    "workspace_all_features",
    "bench_modbus",
    "bench_opcua",
];

/// The authored graph is separate from the stable RS/AR rule families.
#[derive(Default, Serialize)]
pub(super) struct Report {
    pub(super) coverage: &'static str,
    pub(super) target_roots: usize,
    pub(super) source_files: usize,
    pub(super) named_contexts: usize,
    pub(super) declarations_resolved: usize,
    pub(super) findings: Vec<Finding>,
    pub(super) deferred: Vec<Finding>,
    pub(super) unreached_sources: Vec<PathBuf>,
    non_module_sources: Vec<NonModuleSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compiled: Option<CompiledReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compiled_tests: Option<CompiledReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) compiled_test_use_sites: Option<UseSitePolicyReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compiled_macros: Option<MacrosReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_macro_coverage: Option<DefaultCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compiled_test_macros: Option<MacrosReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_macro_coverage: Option<DefaultCoverage>,
    inactive_macros: Vec<InactiveMacro>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generated_sdk: Option<SdkLayout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cargo_profiles: Option<BTreeMap<String, CargoProfile>>,
    #[serde(skip)]
    expanded_macro_sites: BTreeMap<PathBuf, BTreeSet<usize>>,
    #[serde(skip)]
    deferred_leaves: Vec<Finding>,
    #[serde(skip)]
    sources: BTreeSet<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NonModuleSource {
    source: PathBuf,
    kind: String,
    package: String,
    state: NonModuleState,
    inputs_sha256: BTreeMap<PathBuf, String>,
    detail: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceTestLayout {
    features: Vec<String>,
    unit_features: BTreeMap<PathBuf, Vec<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CargoProfile {
    roots: usize,
    units: usize,
    authored_sources: usize,
    generated_sdk_sources: usize,
    events_sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum NonModuleState {
    AuthoredWiringConfirmed,
    CompilerEvidenceConfirmed,
    Deferred,
}

fn read_cargo_profiles(root: &Path) -> AnyhowResult<Option<BTreeMap<String, CargoProfile>>> {
    let Some(directory) = env::var_os(CARGO_PROFILE_ENV) else {
        return Ok(None);
    };
    let output = Command::new("python3.13")
        .args(["-B", "ng-gateway-xtask/verification/legal_cargo.py"])
        .arg(directory)
        .current_dir(root)
        .output()
        .context("Verify the current legal Cargo compilation profiles")?;
    ensure!(
        output.status.success(),
        "Invalid legal Cargo profile evidence: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let profiles: BTreeMap<String, CargoProfile> = serde_json::from_slice(&output.stdout)?;
    ensure!(
        profiles.keys().map(String::as_str).collect::<BTreeSet<_>>()
            == BTreeSet::from(CARGO_PROFILES)
            && profiles.values().all(|profile| profile.roots > 0
                && profile.units >= profile.roots
                && profile.authored_sources >= profile.roots
                && profile.events_sha256.len() == 64
                && profile
                    .events_sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))),
        "Missing legal Cargo profile or its concrete compiler units"
    );
    Ok(Some(profiles))
}

impl Report {
    /// Keep Rust scanning intact, then distinguish external source consumers from module roots.
    pub(super) fn classify_non_module_sources(&mut self, root: &Path) -> AnyhowResult<()> {
        let output = Command::new("python3.13")
            .args([
                "-B",
                "ng-gateway-xtask/verification/architecture/non_module_sources.py",
            ])
            .current_dir(root)
            .output()
            .context("Read non-module Rust source ownership")?;
        ensure!(
            output.status.success(),
            "Non-module source ownership failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let reports: Vec<NonModuleSource> = serde_json::from_slice(&output.stdout)?;
        let mut seen = BTreeSet::new();
        for source in reports {
            ensure!(
                seen.insert(source.source.clone()),
                "Duplicate non-module source ownership"
            );
            if self.sources.contains(&source.source) {
                continue;
            }
            if self.unreached_sources.contains(&source.source) {
                match source.state {
                    NonModuleState::AuthoredWiringConfirmed
                    | NonModuleState::CompilerEvidenceConfirmed => {
                        self.unreached_sources.retain(|name| name != &source.source);
                    }
                    NonModuleState::Deferred => {
                        self.deferred.push(Finding {
                            kind: "non_module_source_requires_proof",
                            source: source.source.clone(),
                            package: source.package.clone(),
                            line: 1,
                            expected: None,
                            detail: source.detail.clone(),
                        });
                    }
                }
                self.non_module_sources.push(source);
            }
        }
        self.deferred.sort();
        Ok(())
    }

    /// Add compiler-observed positive parent edges without deciding absence or leaf coverage.
    pub(super) fn bind_compiled(
        &mut self,
        root: &Path,
        workspace: &Workspace,
        tool_workspace: &Workspace,
        assembly: &mut Assembly,
    ) -> AnyhowResult<()> {
        self.inactive_macros = target_guards::prove(root, &self.deferred)?;
        self.deferred.retain(|item| {
            item.kind != "macro_items_require_expansion"
                || !self
                    .inactive_macros
                    .iter()
                    .any(|proved| proved.source == item.source && proved.line == item.line)
        });
        self.generated_sdk = generated::sdk_layout(root, &self.deferred)?;
        if let Some(layout) = &self.generated_sdk {
            self.deferred.retain(|row| {
                row.kind != "include_requires_expansion"
                    || row.source != Path::new("ng-gateway-sdk/src/lib.rs")
                    || row.line != layout.line
            });
        }
        self.compiled = CompiledReport::read(root, workspace, assembly, None)?;
        self.compiled_macros = MacrosReport::read(root, workspace, assembly, &self.deferred)?;
        self.bind_test_layout(root, workspace, tool_workspace)?;
        self.cargo_profiles = read_cargo_profiles(root)?;
        self.findings.extend(
            self.compiled
                .iter()
                .chain(&self.compiled_tests)
                .flat_map(|report| report.findings()),
        );
        self.findings.sort();
        self.findings.dedup();
        if self.compiled_macros.is_some() || self.compiled_test_macros.is_some() {
            let core = standard_library_source(root)?.join("core/src/lib.rs");
            let default_sites = self
                .compiled_macros
                .as_ref()
                .map(|report| report.checked_sites(&core));
            let test_sites = self
                .compiled_test_macros
                .as_ref()
                .map(|report| report.checked_sites(&core));
            self.default_macro_coverage = default_sites
                .as_ref()
                .map(|sites| DefaultCoverage::from_sites(&self.deferred, sites));
            self.test_macro_coverage = test_sites
                .as_ref()
                .map(|sites| DefaultCoverage::from_sites(&self.deferred, sites));
            let mut observed = default_sites.unwrap_or_default();
            for (site, resolved) in test_sites.unwrap_or_default() {
                observed
                    .entry(site)
                    .and_modify(|previous| *previous &= resolved)
                    .or_insert(resolved);
            }
            for ((source, line), resolved) in observed {
                if resolved {
                    self.expanded_macro_sites
                        .entry(source.to_path_buf())
                        .or_default()
                        .insert(line);
                }
            }
        }
        Ok(())
    }

    fn bind_test_layout(
        &mut self,
        root: &Path,
        workspace: &Workspace,
        tool_workspace: &Workspace,
    ) -> AnyhowResult<()> {
        let Some(directory) = env::var_os(TEST_LAYOUT_ENV).map(PathBuf::from) else {
            return Ok(());
        };
        let verification = Command::new("python3.13")
            .args([
                "-B",
                "ng-gateway-xtask/verification/architecture/capture_semantic.py",
                "--verify-test-layout",
            ])
            .arg(&directory)
            .current_dir(root)
            .output()
            .context("Verify captured Cargo test layout")?;
        ensure!(
            verification.status.success(),
            "Invalid Cargo test layout evidence: {}",
            String::from_utf8_lossy(&verification.stderr)
        );
        let proof: WorkspaceTestLayout = serde_json::from_slice(&verification.stdout)?;
        let mut assembly = Assembly::for_test_layout(root, &directory, proof.features)?;
        self.compiled_tests =
            CompiledReport::read(root, workspace, &mut assembly, Some(&proof.unit_features))?;
        self.compiled_test_use_sites = UseSitePolicyReport::read(
            root,
            workspace,
            tool_workspace,
            &mut assembly,
            Some(&proof.unit_features),
        )?;
        self.compiled_test_macros = Some(MacrosReport::read_tests(
            root,
            workspace,
            &mut assembly,
            &self.deferred,
        )?);
        Ok(())
    }

    /// Report missing source provenance independently of legal Cargo context coverage.
    pub(super) fn has_open_generated_sources(&self) -> bool {
        self.deferred.iter().any(|finding| {
            finding.kind != "macro_items_require_expansion"
                || self
                    .expanded_macro_sites
                    .get(&finding.source)
                    .is_none_or(|lines| !lines.contains(&finding.line))
        })
    }

    /// Record authored files that still lack a declaration or expansion owner.
    pub(super) fn include_authored_source(&mut self, source: &Path) {
        if !self.sources.contains(source) {
            self.unreached_sources.push(source.to_path_buf());
        }
    }

    /// Positive compiler evidence must accompany a fully resolved authored graph.
    pub(super) fn finish(&mut self) {
        if self.target_roots > 0
            && self.source_files > 0
            && self.named_contexts > 0
            && self.declarations_resolved > 0
            && self
                .compiled
                .as_ref()
                .is_some_and(CompiledReport::covers_target_roots)
            && self
                .compiled_tests
                .as_ref()
                .is_some_and(CompiledReport::covers_target_roots)
            && self.cargo_profiles.is_some()
            && !self.has_open_generated_sources()
            && self.unreached_sources.is_empty()
        {
            self.deferred.clear();
            self.findings.append(&mut self.deferred_leaves);
            self.findings.sort();
            self.findings.dedup();
            self.coverage = "complete";
        }
    }

    /// Present module file ownership separately from the stable rule findings.
    pub(super) fn write_text(&self, mut output: impl Write) -> StdResult<()> {
        if let Some(coverage) = &self.default_macro_coverage {
            coverage.write_text("Default", &mut output)?;
        }
        if let Some(coverage) = &self.test_macro_coverage {
            coverage.write_text("Workspace test", &mut output)?;
        }
        writeln!(
            output,
            "Module layout {}: {} Cargo roots, {} source files, {} findings, {} deferred contexts, {} unreached sources",
            self.coverage,
            self.target_roots,
            self.source_files,
            self.findings.len(),
            self.deferred.len(),
            self.unreached_sources.len()
        )?;
        for compiled in self.compiled.iter().chain(&self.compiled_tests) {
            compiled.write_text(&mut output)?;
        }
        if let Some(profiles) = &self.cargo_profiles {
            for (name, profile) in profiles {
                writeln!(output, "Cargo profile {name}: {} roots, {} compiler units, {} authored Rust sources, {} generated SDK sources",
                    profile.roots, profile.units, profile.authored_sources, profile.generated_sdk_sources)?;
            }
        }
        if let Some(macros) = &self.compiled_macros {
            macros.write_text(&mut output)?;
        }
        for source in &self.non_module_sources {
            writeln!(
                output,
                "{} module_layout {} {}",
                source.source.display(),
                source.kind,
                source.detail
            )?;
        }
        for finding in &self.findings {
            writeln!(
                output,
                "{}:{} module_layout {} {}",
                finding.source.display(),
                finding.line,
                finding.kind,
                finding.detail
            )?;
            if let Some(expected) = &finding.expected {
                writeln!(output, "  Expected {}", expected.display())?;
            }
        }
        Ok(())
    }
}

/// One observed source layout or one source edge requiring compiled evidence.
#[derive(Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) struct Finding {
    pub(super) kind: &'static str,
    pub(super) source: PathBuf,
    package: String,
    line: usize,
    expected: Option<PathBuf>,
    detail: String,
}

impl Finding {
    fn parent(source: &Path, package: &str) -> Option<Self> {
        if source.file_name()? == "mod.rs" {
            return None;
        }
        let expected = source.parent()?.join(source.file_stem()?).join("mod.rs");
        Some(Self {
            kind: "parent_requires_mod_rs",
            source: source.into(),
            package: package.into(),
            line: 1,
            expected: Some(expected),
            detail: "file-backed module declares children in separate sources".into(),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum FileRole {
    Target,
    Named,
    Included,
}

#[derive(Clone, Copy, Default)]
struct Children {
    external: bool,
    unresolved: bool,
}

impl Children {
    fn merge(&mut self, other: Self) {
        self.external |= other.external;
        self.unresolved |= other.unresolved;
    }
}

#[derive(Default)]
struct Paths {
    direct: Option<PathBuf>,
    conditional: Vec<PathBuf>,
    gated: bool,
    unsupported: bool,
}

impl Paths {
    fn from_attrs(attrs: &[Attribute]) -> Self {
        let mut paths = Self::default();
        for attr in attrs {
            paths.read(&attr.meta, false);
        }
        paths
    }

    fn read(&mut self, meta: &Meta, conditional: bool) {
        if meta.path().is_ident("cfg") {
            self.gated = true;
        } else if let Meta::List(list) = meta {
            if list.path.is_ident("cfg_attr") {
                self.gated = true;
                match list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) {
                    Ok(args) => {
                        for attr in args.iter().skip(1) {
                            self.read(attr, true);
                        }
                    }
                    Err(_) => self.unsupported = true,
                }
            } else if meta.path().is_ident("path") {
                self.unsupported = true;
            }
        } else if meta.path().is_ident("path") {
            let Meta::NameValue(value) = meta else {
                self.unsupported = true;
                return;
            };
            let Expr::Lit(expr) = &value.value else {
                self.unsupported = true;
                return;
            };
            let Lit::Str(value) = &expr.lit else {
                self.unsupported = true;
                return;
            };
            let path = PathBuf::from(value.value());
            if conditional {
                self.conditional.push(path);
            } else if self.direct.replace(path).is_some() {
                self.unsupported = true;
            }
        }
    }
}

struct Scanner<'a> {
    root: &'a Path,
    report: Report,
    found: BTreeSet<PathBuf>,
    active: BTreeSet<PathBuf>,
    resolved: BTreeMap<(String, PathBuf, PathBuf, FileRole), Children>,
}

/// Keep Cargo roots distinct even when one source is also a named module.
pub(super) fn inspect(root: &Path, roots: &[(PathBuf, String)]) -> Report {
    let mut report = Report {
        coverage: "authored_cargo_module_graph",
        target_roots: roots.len(),
        ..Report::default()
    };
    let canonical_root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) => {
            report.findings.push(Finding {
                kind: "unreadable_workspace_root",
                source: root.to_path_buf(),
                package: String::new(),
                line: 1,
                expected: None,
                detail: error.to_string(),
            });
            return report;
        }
    };
    let mut scanner = Scanner {
        root: &canonical_root,
        report,
        found: BTreeSet::new(),
        active: BTreeSet::new(),
        resolved: BTreeMap::new(),
    };
    for (path, package) in roots {
        match scanner.resolve(&canonical_root.join(path)) {
            Ok(Some(source)) => {
                if let Some(directory) = source.parent() {
                    scanner.file(&source, directory, package, FileRole::Target);
                }
            }
            Ok(None) => scanner.note(
                (path, package, 1),
                "missing_cargo_root",
                None,
                "Cargo target has no file".into(),
                false,
            ),
            Err(error) => scanner.note(
                (path, package, 1),
                "unreadable_cargo_root",
                None,
                error.to_string(),
                false,
            ),
        }
    }
    scanner.report.sources = scanner
        .found
        .iter()
        .map(|path| scanner.relative(path))
        .collect();
    scanner.report.source_files = scanner.report.sources.len();
    scanner.report.findings.sort();
    scanner.report.findings.dedup();
    scanner.report.deferred.sort();
    scanner.report.deferred.dedup();
    scanner.report
}

impl Scanner<'_> {
    fn relative(&self, path: &Path) -> PathBuf {
        path.strip_prefix(self.root).unwrap_or(path).to_path_buf()
    }

    fn note(
        &mut self,
        (source, package, line): (&Path, &str, usize),
        kind: &'static str,
        expected: Option<PathBuf>,
        detail: String,
        deferred: bool,
    ) {
        let finding = Finding {
            source: self.relative(source),
            package: package.to_owned(),
            line,
            kind,
            expected: expected.map(|path| self.relative(&path)),
            detail,
        };
        if deferred {
            self.report.deferred.push(finding);
        } else {
            self.report.findings.push(finding);
        }
    }

    /// Follow explicit relative paths but never inspect aliased or foreign source files.
    fn resolve(&self, path: &Path) -> StdResult<Option<PathBuf>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == StdErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(IoError::new(
                StdErrorKind::InvalidData,
                "module source is not a regular file",
            ));
        }
        let canonical = path.canonicalize()?;
        let relative = canonical.strip_prefix(self.root).map_err(|_| {
            IoError::new(
                StdErrorKind::InvalidData,
                "module source is outside the workspace",
            )
        })?;
        if relative.starts_with("third-party") {
            return Err(IoError::new(
                StdErrorKind::InvalidData,
                "module source belongs to third-party",
            ));
        }
        Ok(Some(canonical))
    }

    fn file(&mut self, source: &Path, directory: &Path, package: &str, role: FileRole) -> Children {
        let context = (
            package.to_owned(),
            source.to_path_buf(),
            directory.to_path_buf(),
            role,
        );
        if let Some(children) = self.resolved.get(&context) {
            return *children;
        }
        if !self.active.insert(source.to_path_buf()) {
            self.note(
                (source, package, 1),
                "cyclic_module_source",
                None,
                "module file appears in its own declaration ancestry".into(),
                false,
            );
            return Children {
                unresolved: true,
                ..Children::default()
            };
        }
        let parsed = fs::read_to_string(source)
            .map_err(|e| e.to_string())
            .and_then(|text| syn::parse_file(&text).map_err(|e| e.to_string()));
        let children = match parsed {
            Ok(parsed) => {
                self.found.insert(source.to_path_buf());
                self.items(&parsed.items, source, directory, package, false)
            }
            Err(detail) => {
                self.note(
                    (source, package, 1),
                    "unreadable_module_source",
                    None,
                    detail,
                    false,
                );
                Children {
                    unresolved: true,
                    ..Children::default()
                }
            }
        };
        if role == FileRole::Named {
            self.report.named_contexts += 1;
            self.layout(source, package, children);
        }
        self.active.remove(source);
        self.resolved.insert(context, children);
        children
    }

    fn layout(&mut self, source: &Path, package: &str, children: Children) {
        let Some(directory) = source.parent() else {
            return;
        };
        let is_directory_module = source.file_name().is_some_and(|name| name == "mod.rs");
        if children.external {
            if let Some(finding) = Finding::parent(&self.relative(source), package) {
                self.report.findings.push(finding);
            }
        } else if is_directory_module {
            if let Some(folder) = directory.file_name().and_then(|name| name.to_str()) {
                let leaf = Finding {
                    kind: "leaf_requires_named_file",
                    source: self.relative(source),
                    package: package.to_owned(),
                    line: 1,
                    expected: Some(
                        self.relative(&directory.with_file_name(format!("{folder}.rs"))),
                    ),
                    detail: "file-backed leaf has no separate child source".into(),
                };
                if children.unresolved {
                    self.report.deferred_leaves.push(leaf);
                } else {
                    self.report.findings.push(leaf);
                }
            }
        }
    }

    fn items(
        &mut self,
        items: &[Item],
        source: &Path,
        directory: &Path,
        package: &str,
        inline: bool,
    ) -> Children {
        let mut children = Children::default();
        for item in items {
            let observed = match item {
                Item::Mod(module) => self.declaration(module, source, directory, package, inline),
                Item::Macro(invocation) if invocation.mac.path.is_ident("include") => {
                    self.include(invocation, source, package)
                }
                Item::Macro(invocation) if invocation.ident.is_none() => {
                    self.note(
                        (source, package, invocation.span().start().line),
                        "macro_items_require_expansion",
                        None,
                        "item macro may declare file-backed modules".into(),
                        true,
                    );
                    Children {
                        unresolved: true,
                        ..Children::default()
                    }
                }
                _ => Children::default(),
            };
            children.merge(observed);
        }
        children
    }

    fn include(&mut self, invocation: &ItemMacro, source: &Path, package: &str) -> Children {
        let span = invocation.span().start().line;
        if let (Ok(name), Some(directory)) =
            (invocation.mac.parse_body::<LitStr>(), source.parent())
        {
            let requested = directory.join(name.value());
            match self.resolve(&requested) {
                Ok(Some(path)) => {
                    if let Some(directory) = path.parent() {
                        return self.file(&path, directory, package, FileRole::Included);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    self.note(
                        (source, package, span),
                        "include_requires_resolution",
                        Some(requested),
                        error.to_string(),
                        true,
                    );
                    return Children {
                        unresolved: true,
                        ..Children::default()
                    };
                }
            }
        }
        self.note(
            (source, package, span),
            "include_requires_expansion",
            None,
            "generated or nonliteral include! needs compiler module facts".into(),
            true,
        );
        Children {
            unresolved: true,
            ..Children::default()
        }
    }

    fn declaration(
        &mut self,
        module: &ItemMod,
        source: &Path,
        directory: &Path,
        package: &str,
        inline: bool,
    ) -> Children {
        let name = module.ident.unraw().to_string();
        let line = module.ident.span().start().line;
        let paths = Paths::from_attrs(&module.attrs);
        let Some(declaring_directory) = source.parent() else {
            return Children::default();
        };
        let explicit_base = if inline {
            directory
        } else {
            declaring_directory
        };
        let mut children = Children::default();
        if paths.unsupported {
            self.note(
                (source, package, line),
                "module_attribute_requires_resolution",
                None,
                format!("The path attributes of {name} need compiled context"),
                true,
            );
            children.unresolved = true;
        }
        if let Some((_, items)) = &module.content {
            if paths.direct.is_none() {
                children.merge(self.items(items, source, &directory.join(&name), package, true));
            }
            for path in paths.direct.iter().chain(&paths.conditional) {
                children.merge(self.items(items, source, &explicit_base.join(path), package, true));
            }
            return children;
        }
        if paths.direct.is_none() && !paths.unsupported {
            let leaf = directory.join(format!("{name}.rs"));
            let parent = directory.join(&name).join("mod.rs");
            match (self.resolve(&leaf), self.resolve(&parent)) {
                (Ok(Some(_)), Ok(Some(_))) => {
                    self.note(
                        (source, package, line),
                        "ambiguous_module_files",
                        Some(parent),
                        format!("Both source layouts exist for {name}"),
                        false,
                    );
                    children.unresolved = true;
                }
                (Ok(Some(found)), Ok(None)) | (Ok(None), Ok(Some(found))) => {
                    children.external = true;
                    self.report.declarations_resolved += 1;
                    self.file(&found, &directory.join(&name), package, FileRole::Named);
                }
                (Ok(None), Ok(None)) => {
                    self.note(
                        (source, package, line),
                        "unresolved_module_file",
                        Some(leaf),
                        format!("No default source file for {name}"),
                        paths.gated || !paths.conditional.is_empty(),
                    );
                    children.unresolved = true;
                }
                (Err(error), _) | (_, Err(error)) => {
                    self.note(
                        (source, package, line),
                        "unreadable_module_file",
                        None,
                        error.to_string(),
                        paths.gated,
                    );
                    children.unresolved = true;
                }
            }
        }
        for path in paths.direct.iter().chain(&paths.conditional) {
            let requested = explicit_base.join(path);
            match self.resolve(&requested) {
                Ok(Some(found)) => {
                    if let Some(directory) = found.parent() {
                        children.external = true;
                        self.report.declarations_resolved += 1;
                        self.file(&found, directory, package, FileRole::Named);
                    }
                }
                result => {
                    let detail = result.err().map_or_else(
                        || format!("Missing explicit source for {name}"),
                        |error| error.to_string(),
                    );
                    self.note(
                        (source, package, line),
                        "unresolved_path_module",
                        Some(requested),
                        detail,
                        paths.gated,
                    );
                    children.unresolved = true;
                }
            }
        }
        children
    }
}
