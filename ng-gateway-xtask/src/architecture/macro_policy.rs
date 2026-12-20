//! Check compiled macro imports and prerequisites using the invoking Cargo graph.

use super::{
    authored::FORWARDING_IMPORT,
    semantic_receipt::{standard_library_source, Assembly, Receipt, Span},
    workspace::Workspace,
    Severity,
};
use crate::architecture::dependency_graph::Report as DependencyGraphReport;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub(super) const RULE: &str = "AR007";
const REPORT_FILE: &str = "macro-dependencies.json";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Query {
    ExpandedMacro {
        span: Span,
        expansions: Vec<Expansion>,
    },
}
#[derive(Deserialize)]
struct Expansion {
    definition: String,
    definition_source: Option<SourceSpan>,
    output_bytes: usize,
    imports: Vec<ExpandedImport>,
    absolute_roots: Vec<Root>,
}

#[derive(Clone, Deserialize, Serialize)]
struct SourceSpan {
    path: PathBuf,
    span: Span,
}

#[derive(Deserialize)]
struct ExpandedImport {
    visibility: Option<String>,
    span: Span,
    origin: Option<SourceSpan>,
}

#[derive(Deserialize)]
struct Root {
    dependency_name: String,
    span: Span,
    owner: Option<Owner>,
}

#[derive(Deserialize)]
struct Owner {
    crate_root: PathBuf,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: String,
    expansions_checked: usize,
    external_roots_checked: usize,
    findings: Vec<Finding>,
    unresolved: Vec<Occurrence>,
    forwarding_findings: Vec<ForwardingFinding>,
    forwarding_pending: Vec<Forwarding>,
}

#[derive(Serialize)]
struct ForwardingFinding {
    rule_id: &'static str,
    severity: Severity,
    #[serde(flatten)]
    occurrence: Forwarding,
}

#[derive(Serialize)]
struct Forwarding {
    package: String,
    file: PathBuf,
    invocation: Span,
    expanded_span: Span,
    macro_definition: String,
    definition_source: Option<SourceSpan>,
    import_origin: Option<SourceSpan>,
    visibility: String,
}

#[derive(Serialize)]
struct Finding {
    rule_id: &'static str,
    severity: Severity,
    #[serde(flatten)]
    occurrence: Occurrence,
    dependency_crate_root: PathBuf,
}

#[derive(Serialize)]
struct Occurrence {
    package: String,
    file: PathBuf,
    invocation: Span,
    expanded_span: Span,
    macro_definition: String,
    dependency_name: String,
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.findings
            .iter()
            .map(|row| (row.rule_id, row.severity))
            .chain(
                self.forwarding_findings
                    .iter()
                    .map(|row| (row.rule_id, row.severity)),
            )
    }

    /// Apply direct Cargo dependency requirements to the selected real macro outputs.
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        graph: &DependencyGraphReport,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        let Some(semantic) = Receipt::<Query>::read(root, REPORT_FILE, assembly)? else {
            return Ok(None);
        };
        semantic.require_source(Path::new("ng-gateway-xtask/semantic/src/expansions.rs"))?;
        let sysroot = standard_library_source(root)?;
        let mut result = Self {
            scope: "selected_default_macro_absolute_roots",
            receipt_sha256: semantic.sha256,
            expansions_checked: 0,
            external_roots_checked: 0,
            findings: Vec::new(),
            unresolved: Vec::new(),
            forwarding_findings: Vec::new(),
            forwarding_pending: Vec::new(),
        };
        for file in semantic.files {
            let absolute = root.join(&file.file);
            let package = workspace
                .source_owner(&absolute)
                .context("Macro caller has no Cargo owner")?;
            let source = fs::read_to_string(absolute)?;
            let mut seen = BTreeSet::new();
            for Query::ExpandedMacro { span, expansions } in file.results {
                ensure!(
                    span.start < span.end
                        && source.get(span.start..span.end).is_some()
                        && seen.insert(span)
                        && !expansions.is_empty(),
                    "Invalid compiled macro evidence in {}",
                    file.file.display()
                );
                for expansion in expansions {
                    result.expansions_checked += 1;
                    for import in expansion.imports {
                        let Some(visibility) = import.visibility else {
                            continue;
                        };
                        ensure!(
                            import.span.start < import.span.end
                                && import.span.end <= expansion.output_bytes
                                && !visibility.trim().is_empty(),
                            "Invalid expanded forwarding coordinate"
                        );
                        let occurrence = Forwarding {
                            package: package.name.clone(),
                            file: file.file.clone(),
                            invocation: span,
                            expanded_span: import.span,
                            macro_definition: expansion.definition.clone(),
                            definition_source: expansion.definition_source.clone(),
                            import_origin: import.origin,
                            visibility,
                        };
                        if occurrence.has_authored_definition(root, workspace, assembly)? {
                            result.forwarding_findings.push(ForwardingFinding {
                                rule_id: FORWARDING_IMPORT,
                                severity: Severity::Hard,
                                occurrence,
                            });
                        } else {
                            result.forwarding_pending.push(occurrence);
                        }
                    }
                    for external in expansion.absolute_roots {
                        ensure!(
                            external.span.start < external.span.end
                                && external.span.end <= expansion.output_bytes,
                            "Invalid expanded dependency coordinate"
                        );
                        result.external_roots_checked += 1;
                        let occurrence = Occurrence {
                            package: package.name.clone(),
                            file: file.file.clone(),
                            invocation: span,
                            expanded_span: external.span,
                            macro_definition: expansion.definition.clone(),
                            dependency_name: external.dependency_name,
                        };
                        let Some(owner) = external.owner else {
                            result.unresolved.push(occurrence);
                            continue;
                        };
                        let standard = owner.crate_root.starts_with(&sysroot)
                            && matches!(
                                occurrence.dependency_name.as_str(),
                                "core" | "std" | "alloc" | "proc_macro"
                            );
                        let same_crate = package
                            .targets
                            .iter()
                            .any(|target| target.src_path == owner.crate_root);
                        if !standard
                            && !same_crate
                            && !graph.is_direct_normal_extern(
                                &package.manifest_path,
                                &occurrence.dependency_name,
                                &owner.crate_root,
                            )?
                        {
                            result.findings.push(Finding {
                                rule_id: RULE,
                                severity: Severity::Hard,
                                occurrence,
                                dependency_crate_root: owner.crate_root,
                            });
                        }
                    }
                }
            }
        }
        Ok(Some(result))
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        writeln!(
            output,
            "{RULE}: {} expansions, {} absolute roots, {} unresolved",
            self.expansions_checked,
            self.external_roots_checked,
            self.unresolved.len()
        )?;
        writeln!(
            output,
            "{FORWARDING_IMPORT}: {} selected macro forwarding findings, {} pending origins",
            self.forwarding_findings.len(),
            self.forwarding_pending.len()
        )?;
        for row in &self.forwarding_findings {
            let source = &row.occurrence;
            writeln!(
                output,
                "{} {} {}: macro {} bytes {}..{} emitted {} use",
                row.rule_id,
                row.severity,
                source.file.display(),
                source.macro_definition,
                source.expanded_span.start,
                source.expanded_span.end,
                source.visibility
            )?;
        }
        for row in &self.findings {
            let source = &row.occurrence;
            writeln!(
                output,
                "{} {} {} {} uses {} from {}",
                row.rule_id,
                row.severity,
                source.package,
                source.macro_definition,
                source.dependency_name,
                row.dependency_crate_root.display()
            )?;
        }
        Ok(())
    }
}

impl Forwarding {
    /// Require a real first-party macro definition in the same compiler source manifest.
    fn has_authored_definition(
        &self,
        root: &Path,
        workspace: &Workspace,
        assembly: &Assembly,
    ) -> AnyhowResult<bool> {
        let Some(definition) = &self.definition_source else {
            return Ok(false);
        };
        let (Ok(relative), Some(_)) = (
            definition.path.strip_prefix(root),
            workspace.source_owner(&definition.path),
        ) else {
            return Ok(false);
        };
        if !assembly.contains_source(relative) {
            return Ok(false);
        }
        let source = fs::read_to_string(&definition.path)?;
        ensure!(
            definition.span.start < definition.span.end
                && source
                    .get(definition.span.start..definition.span.end)
                    .is_some(),
            "Forwarding macro definition span is not in the current source"
        );
        Ok(true)
    }
}
