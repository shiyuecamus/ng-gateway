//! Resolve standard-library panic-capable methods before reviewing error paths.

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

pub(super) const RULE: &str = "RS005";
const REPORT_FILE: &str = "fallible-methods.json";

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum MethodOwner {
    Inherent,
    Trait,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Query {
    ResolvedMethod {
        span: Span,
        expanded_span: Option<Span>,
        name: String,
        owner: MethodOwner,
        crate_root: PathBuf,
        definition: String,
    },
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: String,
    methods_checked: usize,
    reviews: Vec<Review>,
}

#[derive(Serialize)]
struct Review {
    rule_id: &'static str,
    severity: Severity,
    package: String,
    file: PathBuf,
    span: Span,
    expanded_span: Option<Span>,
    method: String,
    owner_definition: String,
    owner_crate_root: PathBuf,
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.reviews.iter().map(|row| (row.rule_id, row.severity))
    }

    /// Identify panic-capable methods and retain their authored and expanded coordinates.
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        let Some(semantic) = Receipt::<Query>::read(root, REPORT_FILE, assembly)? else {
            return Ok(None);
        };
        let core = standard_library_source(root)?.join("core/src/lib.rs");
        let mut report = Self {
            scope: "selected_default_fallible_method_identities",
            receipt_sha256: semantic.sha256,
            methods_checked: 0,
            reviews: Vec::new(),
        };
        for file in semantic.files {
            let absolute = root.join(&file.file);
            let package = workspace
                .source_owner(&absolute)
                .context("Compiled method call has no first-party Cargo owner")?;
            let source = fs::read_to_string(absolute)?;
            let mut seen = BTreeSet::new();
            for Query::ResolvedMethod {
                span,
                expanded_span,
                name,
                owner,
                crate_root,
                definition,
            } in file.results
            {
                ensure!(
                    span.start < span.end
                        && source.get(span.start..span.end).is_some()
                        && expanded_span.is_none_or(|span| span.start < span.end)
                        && seen.insert(span),
                    "Invalid compiled method identity in {}",
                    file.file.display()
                );
                report.methods_checked += 1;
                let panic_capable = matches!(
                    (definition.as_str(), name.as_str()),
                    ("option::Option" | "result::Result", "unwrap" | "expect")
                        | ("result::Result", "unwrap_err" | "expect_err")
                );
                if panic_capable && matches!(owner, MethodOwner::Inherent) && crate_root == core {
                    // A resolved method supplies panic semantics. A behavioral proof supplies
                    // reachability, the input causing failure, and the appropriate typed error.
                    report.reviews.push(Review {
                        rule_id: RULE,
                        severity: Severity::Review,
                        package: package.name.clone(),
                        file: file.file.clone(),
                        span,
                        expanded_span,
                        method: name,
                        owner_definition: definition,
                        owner_crate_root: crate_root,
                    });
                }
            }
        }
        report
            .reviews
            .sort_unstable_by(|a, b| (&a.file, a.span).cmp(&(&b.file, b.span)));
        Ok(Some(report))
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        for row in &self.reviews {
            writeln!(
                output,
                "{} {} {}:{} {}::{} requires an error-path proof",
                row.rule_id,
                row.severity,
                row.file.display(),
                row.span.start,
                row.owner_definition,
                row.method
            )?;
        }
        Ok(())
    }
}
