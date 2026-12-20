//! Reject authored glob imports in actual production Cargo module contexts.

use super::{
    semantic_receipt::{Assembly, Receipt, Span},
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

pub(super) const RULE: &str = "RS003";
const REPORT_FILE: &str = "globs.json";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Query {
    AuthoredImportGlobs { contexts: Vec<Module> },
}

#[derive(Deserialize)]
struct Module {
    crate_root: PathBuf,
    segments: Vec<String>,
    cfg_flags: Vec<String>,
    globs: Vec<Glob>,
}

#[derive(Deserialize)]
struct Glob {
    span: Span,
    inline_modules: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: String,
    production_contexts: usize,
    integration_test_contexts: usize,
    findings: Vec<Finding>,
}

#[derive(Serialize)]
struct Finding {
    rule_id: &'static str,
    severity: Severity,
    package: String,
    file: PathBuf,
    crate_root: PathBuf,
    module: Vec<String>,
    span: Span,
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.findings.iter().map(|row| (row.rule_id, row.severity))
    }

    /// Attribute each authored star independently of which other targets reuse its file.
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        let Some(semantic) = Receipt::<Query>::read(root, REPORT_FILE, assembly)? else {
            return Ok(None);
        };
        semantic.require_source(Path::new("ng-gateway-xtask/semantic/src/import_origins.rs"))?;
        let mut result = Self {
            scope: "selected_default_compiled_import_contexts",
            receipt_sha256: semantic.sha256,
            production_contexts: 0,
            integration_test_contexts: 0,
            findings: Vec::new(),
        };
        for file in semantic.files {
            let source = fs::read(root.join(&file.file))?;
            let mut seen = BTreeSet::new();
            for Query::AuthoredImportGlobs { contexts } in file.results {
                ensure!(
                    !contexts.is_empty(),
                    "Glob report omits compiled module contexts"
                );
                for context in contexts {
                    ensure!(
                        seen.insert((context.crate_root.clone(), context.segments.clone())),
                        "Repeated compiled import scope"
                    );
                    let mut targets = workspace
                        .first_party()
                        .flat_map(|member| {
                            member.targets.iter().map(move |target| (member, target))
                        })
                        .filter(|(_, target)| target.src_path == context.crate_root);
                    let (package, target) = targets
                        .next()
                        .context("Import context has no declared first-party Cargo target")?;
                    ensure!(
                        targets.next().is_none(),
                        "Import context has an ambiguous Cargo target"
                    );
                    let test = target.kind.iter().any(|kind| kind == "test");
                    ensure!(
                        test || !context.cfg_flags.iter().any(|flag| flag == "test"),
                        "Default production import scope contains a test-mode crate"
                    );
                    if test {
                        result.integration_test_contexts += 1;
                    } else {
                        result.production_contexts += 1;
                    }
                    for glob in context.globs {
                        ensure!(
                            source.get(glob.span.start..glob.span.end) == Some(b"*"),
                            "Compiled glob coordinate does not identify an authored star"
                        );
                        if !test {
                            let module = context
                                .segments
                                .iter()
                                .chain(&glob.inline_modules)
                                .cloned()
                                .collect();
                            result.findings.push(Finding {
                                rule_id: RULE,
                                severity: Severity::Hard,
                                package: package.name.clone(),
                                file: file.file.clone(),
                                crate_root: context.crate_root.clone(),
                                module,
                                span: glob.span,
                            });
                        }
                    }
                }
            }
        }
        result.findings.sort_unstable_by(|a, b| {
            (&a.file, &a.crate_root, &a.module, a.span).cmp(&(
                &b.file,
                &b.crate_root,
                &b.module,
                b.span,
            ))
        });
        Ok(Some(result))
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        for row in &self.findings {
            writeln!(
                output,
                "{} {} {} bytes {}..{} production glob in {}",
                row.rule_id,
                row.severity,
                row.file.display(),
                row.span.start,
                row.span.end,
                row.package
            )?;
        }
        Ok(())
    }
}
