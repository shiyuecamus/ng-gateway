//! Enforce typed error retention on resolved standard conversions.

use super::{
    semantic_receipt::{standard_library_source, Assembly, Receipt, Span},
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

pub(super) const RULE: &str = "CT005";
const REPORT_FILE: &str = "error-conversions.json";

#[derive(Deserialize)]
pub(super) struct Definition {
    pub(super) crate_root: PathBuf,
    pub(super) definition: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Query {
    ErrorConversion {
        span: Span,
        implementation_crate_root: PathBuf,
        conversion_trait: Definition,
        source_type: String,
        source_is_error: bool,
        source_owns_boxed_error: bool,
        destination_is_unit: bool,
        display_only: bool,
    },
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: String,
    implementations_checked: usize,
    findings: Vec<Finding>,
}

#[derive(Serialize)]
struct Finding {
    rule_id: &'static str,
    severity: Severity,
    package: String,
    file: PathBuf,
    span: Span,
    source_type: String,
    erasure: Erasure,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Erasure {
    Unit,
    DisplayOnly,
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.findings.iter().map(|row| (row.rule_id, row.severity))
    }

    /// Verify resolved From implementations before diagnosing discarded error values.
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        let Some(semantic) = Receipt::<Query>::read(root, REPORT_FILE, assembly)? else {
            return Ok(None);
        };
        semantic.require_source(Path::new(
            "ng-gateway-xtask/semantic/src/error_conversions.rs",
        ))?;
        let core = standard_library_source(root)?.join("core/src/lib.rs");
        let mut report = Self {
            scope: "selected_default_error_erasure_conversions",
            receipt_sha256: semantic.sha256,
            implementations_checked: 0,
            findings: Vec::new(),
        };
        for file in semantic.files {
            let absolute = root.join(&file.file);
            let member = workspace
                .source_owner(&absolute)
                .context("Error conversion has no first-party Cargo owner")?;
            let source = fs::read_to_string(absolute)?;
            let mut seen = BTreeSet::new();
            for Query::ErrorConversion {
                span,
                implementation_crate_root,
                conversion_trait,
                source_type,
                source_is_error,
                source_owns_boxed_error,
                destination_is_unit,
                display_only,
            } in file.results
            {
                ensure!(
                    member
                        .targets
                        .iter()
                        .any(|target| target.src_path == implementation_crate_root)
                        && span.start < span.end
                        && source.get(span.start..span.end).is_some()
                        && seen.insert(span)
                        && !source_type.is_empty()
                        && conversion_trait.crate_root == core
                        && conversion_trait.definition == "convert::From",
                    "Invalid error conversion identity in {}",
                    file.file.display()
                );
                report.implementations_checked += 1;
                let has_cause = source_is_error || source_owns_boxed_error;
                ensure!(
                    !display_only || (has_cause && !destination_is_unit),
                    "Invalid display-only conversion evidence"
                );
                let erasure = if has_cause && destination_is_unit {
                    Some(Erasure::Unit)
                } else if display_only {
                    Some(Erasure::DisplayOnly)
                } else {
                    None
                };
                if let Some(erasure) = erasure {
                    report.findings.push(Finding {
                        rule_id: RULE,
                        severity: Severity::Hard,
                        package: member.name.clone(),
                        file: file.file.clone(),
                        span,
                        source_type,
                        erasure,
                    });
                }
            }
        }
        report
            .findings
            .sort_unstable_by(|a, b| (&a.file, a.span).cmp(&(&b.file, b.span)));
        Ok(Some(report))
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        for row in &self.findings {
            writeln!(
                output,
                "{} {} {} bytes {}..{} discards {} through {}",
                row.rule_id,
                row.severity,
                row.file.display(),
                row.span.start,
                row.span.end,
                row.source_type,
                match row.erasure {
                    Erasure::Unit => "conversion to unit",
                    Erasure::DisplayOnly => "display-only conversion",
                }
            )?;
        }
        Ok(())
    }
}
