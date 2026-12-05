//! Bind authored use-site diagnostics to their actual Cargo target and source.

use super::{
    semantic_receipt::{Assembly, Receipt, Span},
    workspace::Workspace,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Query {
    CrateRustUseSites { crates: Vec<CompiledCrate> },
}

#[derive(Deserialize)]
struct CompiledCrate {
    crate_root: PathBuf,
    cfg_flags: Vec<String>,
    cfg_values: BTreeMap<String, Vec<String>>,
    modules: Vec<CompiledModule>,
}

#[derive(Deserialize)]
struct CompiledModule {
    file: PathBuf,
    segments: Vec<String>,
    inspected_paths: usize,
    findings: Vec<Observation>,
}

#[derive(Deserialize, Serialize)]
struct Definition {
    crate_root: PathBuf,
    definition: String,
}

#[derive(Deserialize)]
struct Observation {
    span: Span,
    rule: SiteRule,
    definition: Option<Definition>,
    expected_name: Option<String>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SiteRule {
    QualifiedType,
    QualifiedCallOrValue,
    UnresolvedTypePath,
    StandardErrorAlias,
    ExpandedTestConfiguration,
}

#[derive(Serialize)]
struct Finding {
    rule: SiteRule,
    rule_id: &'static str,
    package: String,
    target: String,
    cargo_root: PathBuf,
    file: PathBuf,
    module: Vec<String>,
    line: usize,
    column: usize,
    span: Span,
    definition: Option<Definition>,
    expected_name: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Report {
    receipt_sha256: String,
    target_roots: usize,
    physical_modules: usize,
    inspected_paths: usize,
    findings: Vec<Finding>,
}

impl Report {
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        tool_workspace: &Workspace,
        assembly: &mut Assembly,
        test_roots: Option<&BTreeMap<PathBuf, Vec<String>>>,
    ) -> AnyhowResult<Option<Self>> {
        let scope = if test_roots.is_some() {
            "use-sites-tests.json"
        } else {
            "use-sites.json"
        };
        let Some(receipt) = Receipt::<Query>::read(root, scope, assembly)? else {
            return Ok(None);
        };
        for source in ["rust_use_sites.rs", "body_test_macros.rs"] {
            receipt.require_source(&Path::new("ng-gateway-xtask/semantic/src").join(source))?;
        }
        let mut expected = BTreeMap::new();
        for package in workspace.first_party().chain(tool_workspace.first_party()) {
            for target in &package.targets {
                let relative = target.src_path.strip_prefix(root)?;
                let standalone = relative.starts_with("ng-gateway-xtask/semantic");
                if !standalone && test_roots.is_some_and(|roots| !roots.contains_key(relative)) {
                    continue;
                }
                ensure!(
                    expected
                        .insert(relative.to_path_buf(), (&package.name, target))
                        .is_none(),
                    "Ambiguous Cargo use-site target {}",
                    relative.display()
                );
            }
        }
        let mut result = Self {
            receipt_sha256: receipt.sha256,
            target_roots: 0,
            physical_modules: 0,
            inspected_paths: 0,
            findings: Vec::new(),
        };
        for file in receipt.files {
            let (package, target) = expected.remove(&file.file).with_context(|| {
                format!(
                    "Undeclared or repeated Rust Cargo root {}",
                    file.file.display()
                )
            })?;
            let [Query::CrateRustUseSites { crates }] = file.results.as_slice() else {
                anyhow::bail!("Missing Rust use-site report for {}", file.file.display());
            };
            let compiled = crates
                .iter()
                .filter(|mode| {
                    mode.cfg_flags.iter().any(|flag| flag == "test") == test_roots.is_some()
                })
                .collect::<Vec<_>>();
            let [compiled] = compiled.as_slice() else {
                anyhow::bail!(
                    "Missing or ambiguous Rust use-site Cargo mode for {}",
                    file.file.display()
                );
            };
            ensure!(
                compiled.crate_root == target.src_path && !compiled.modules.is_empty(),
                "Incomplete Rust use-site scope for {}",
                file.file.display()
            );
            if let Some(features) = test_roots.and_then(|roots| roots.get(&file.file)) {
                let observed = compiled
                    .cfg_values
                    .get("feature")
                    .map_or(&[][..], Vec::as_slice);
                ensure!(
                    observed == features,
                    "Rust use-site findings belong to another feature vector"
                );
            } else if file.file.starts_with("ng-gateway-xtask/semantic") {
                ensure!(
                    compiled.cfg_values.get("feature").is_none_or(Vec::is_empty),
                    "Standalone analysis tools use their own locked default feature selection"
                );
            }
            result.target_roots += 1;
            let mut visited = BTreeSet::new();
            for module in &compiled.modules {
                let relative = module.file.strip_prefix(root)?;
                if relative.starts_with("third-party") || relative.starts_with("target") {
                    continue;
                }
                ensure!(
                    visited.insert((relative, &module.segments)),
                    "Repeated Rust use-site module {}",
                    relative.display()
                );
                let source = fs::read_to_string(&module.file)?;
                result.physical_modules += 1;
                result.inspected_paths += module.inspected_paths;
                for item in &module.findings {
                    let before = source
                        .get(..item.span.start)
                        .context("Invalid Rust use-site start")?;
                    ensure!(
                        source
                            .get(item.span.start..item.span.end)
                            .is_some_and(|text| !text.is_empty()),
                        "Invalid Rust use-site extent"
                    );
                    let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
                    let column = before
                        .rsplit('\n')
                        .next()
                        .context("Missing Rust source line")?
                        .chars()
                        .count()
                        + 1;
                    result.findings.push(Finding {
                        rule: item.rule,
                        rule_id: match item.rule {
                            SiteRule::StandardErrorAlias => "RS004",
                            SiteRule::ExpandedTestConfiguration => "rust-function-test-cfg",
                            _ => "RS001",
                        },
                        package: package.clone(),
                        target: target.name.clone(),
                        cargo_root: file.file.clone(),
                        file: relative.to_path_buf(),
                        module: module.segments.clone(),
                        line,
                        column,
                        span: item.span,
                        definition: item.definition.as_ref().map(|found| Definition {
                            crate_root: found.crate_root.clone(),
                            definition: found.definition.clone(),
                        }),
                        expected_name: item.expected_name.clone(),
                    });
                }
            }
        }
        ensure!(
            expected.is_empty() && result.target_roots > 0 && result.inspected_paths > 0,
            "Rust use-site receipt omitted Cargo roots: {:?}",
            expected.keys()
        );
        result.findings.sort_unstable_by(|left, right| {
            (&left.file, left.span, &left.cargo_root).cmp(&(
                &right.file,
                right.span,
                &right.cargo_root,
            ))
        });
        Ok(Some(result))
    }

    pub(super) fn findings_count(&self) -> usize {
        self.findings.len()
    }
}
