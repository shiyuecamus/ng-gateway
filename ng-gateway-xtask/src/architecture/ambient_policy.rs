//! Identify application-wide process and storage locators in compiled call data.

use super::{
    semantic_receipt::{Assembly, Callee, Receipt, Span},
    workspace::Workspace,
    Severity,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const REPORT_FILE: &str = "ambient-calls.json";
pub(super) const RULE: &str = "AR006";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum QueryResult {
    ModuleBindingAbsent {
        name: String,
        contexts: Vec<ModuleContext>,
    },
    ResolvedCall {
        span: Span,
        expanded_span: Option<Span>,
        callee: Callee,
    },
}

#[derive(Deserialize)]
struct ModuleContext {
    crate_root: PathBuf,
    segments: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: String,
    retired_bindings: BTreeSet<String>,
    call_sites_checked: usize,
    findings: Vec<Finding>,
}

#[derive(Serialize)]
struct Finding {
    rule_id: &'static str,
    severity: Severity,
    package: String,
    file: PathBuf,
    span: Span,
    #[serde(skip_serializing_if = "Option::is_none")]
    expanded_span: Option<Span>,
    callee_crate_root: PathBuf,
    definition: String,
}

struct Locator<'workspace> {
    crate_root: &'workspace Path,
    binding: &'static str,
    definition: &'static str,
}

impl<'workspace> Locator<'workspace> {
    fn library(
        workspace: &'workspace Workspace,
        package: &str,
        binding: &'static str,
        definition: &'static str,
    ) -> AnyhowResult<Self> {
        let member = workspace
            .first_party()
            .find(|member| member.name == package)
            .with_context(|| format!("Ambient locator package {package} is missing"))?;
        let target = member
            .targets
            .iter()
            .find(|target| target.kind == ["lib"])
            .with_context(|| format!("Ambient locator library {package} is missing"))?;
        Ok(Self {
            crate_root: &target.src_path,
            binding,
            definition,
        })
    }

    fn matches(&self, crate_root: &Path, definition: &str) -> bool {
        self.crate_root == crate_root && self.definition == definition
    }
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.findings.iter().map(|row| (row.rule_id, row.severity))
    }

    /// Check every bound call against the owning Cargo library and its canonical definition.
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        let Some(semantic) = Receipt::<QueryResult>::read(root, REPORT_FILE, assembly)? else {
            return Ok(None);
        };
        let locators = [
            Locator::library(
                workspace,
                "ng-gateway-common",
                "NGAppContext",
                "NGAppContext::instance",
            )?,
            Locator::library(
                workspace,
                "ng-gateway-repository",
                "get_db_connection",
                "get_db_connection",
            )?,
        ];
        for locator in &locators {
            semantic.require_source(locator.crate_root.strip_prefix(root)?)?;
        }
        let mut result = Self {
            scope: "selected_default_production_calls",
            receipt_sha256: semantic.sha256,
            retired_bindings: BTreeSet::new(),
            call_sites_checked: 0,
            findings: Vec::new(),
        };
        for file in semantic.files {
            let absolute = root.join(&file.file);
            let owner = workspace
                .source_owner(&absolute)
                .context("Compiled call has no first-party Cargo owner")?;
            let source = fs::read_to_string(&absolute)?;
            let mut seen = BTreeSet::new();
            for query in file.results {
                let (span, expanded_span, callee) = match query {
                    QueryResult::ModuleBindingAbsent { name, contexts } => {
                        ensure!(
                            locators.iter().any(|locator| {
                                locator.binding == name && locator.crate_root == absolute
                            }) && !contexts.is_empty()
                                && contexts.iter().all(|context| {
                                    context.crate_root == absolute && context.segments.is_empty()
                                })
                                && result.retired_bindings.insert(name),
                            "Invalid or repeated locator retirement in {}",
                            file.file.display()
                        );
                        continue;
                    }
                    QueryResult::ResolvedCall {
                        span,
                        expanded_span,
                        callee,
                    } => (span, expanded_span, callee),
                };
                ensure!(
                    span.start < span.end
                        && source.get(span.start..span.end).is_some()
                        && expanded_span.is_none_or(|range| range.start < range.end)
                        && seen.insert(span),
                    "Invalid or repeated compiled call span in {}",
                    file.file.display()
                );
                result.call_sites_checked += 1;
                match callee {
                    Callee::Function {
                        crate_root,
                        definition,
                    } if locators
                        .iter()
                        .any(|locator| locator.matches(&crate_root, &definition)) =>
                    {
                        result.findings.push(Finding {
                            rule_id: RULE,
                            severity: Severity::Hard,
                            package: owner.name.clone(),
                            file: file.file.clone(),
                            span,
                            expanded_span,
                            callee_crate_root: crate_root,
                            definition,
                        });
                    }
                    _ => {}
                }
            }
        }
        ensure!(
            result.retired_bindings.len() == locators.len() && result.call_sites_checked > 0,
            "Compiled locator retirement lacks required roots or caller observations"
        );
        result
            .findings
            .sort_unstable_by(|a, b| (&a.file, a.span).cmp(&(&b.file, b.span)));
        Ok(Some(result))
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        for row in &self.findings {
            writeln!(
                output,
                "{} {} {} {} bytes {}..{} calls {}",
                row.rule_id,
                row.severity,
                row.package,
                row.file.display(),
                row.span.start,
                row.span.end,
                row.definition
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Locator;
    use std::path::Path;

    #[test]
    fn locator_matches_owner_and_definition() {
        let root = Path::new("repository/src/lib.rs");
        let locator = Locator {
            crate_root: root,
            binding: "get_db_connection",
            definition: "get_db_connection",
        };
        assert!(locator.matches(root, "get_db_connection"));
        assert!(!locator.matches(Path::new("other/src/lib.rs"), "get_db_connection"));
        assert!(!locator.matches(root, "Pool::get_db_connection"));
    }
}
