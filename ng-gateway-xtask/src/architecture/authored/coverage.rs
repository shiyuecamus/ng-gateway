//! Report coverage and active findings from the current architecture producers.

use super::{
    native_review::{current_compiler, current_tests, CargoCase},
    Report, SourceCheck, SourceFinding, NATIVE_SAFETY,
};
use crate::architecture::{
    authored::ProtocolBoundaries,
    semantic_receipt::{checked_path, Span},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Result as StdResult, Write},
    mem,
    path::{Path, PathBuf},
    process::Command,
    slice,
};

const FIXTURES: &str = "ng-gateway-xtask/verification/fixture-cases.json";

// The stable foundation rule ranges in V2. These are identities, not coverage claims.
const FAMILIES: [(&str, usize); 4] = [("AR", 9), ("RS", 8), ("FD", 7), ("CT", 8)];

const SELECTED_PRODUCERS: &[(&str, &[&str])] = &[
    ("compiled_public_surface", &["findings"]),
    ("compiled_ambient_calls", &["findings"]),
    (
        "compiled_function_bodies",
        &[
            "factory_findings",
            "unary_findings",
            "multiple_input_reviews",
            "conversion_findings",
            "reviews",
        ],
    ),
    (
        "compiled_macro_dependencies",
        &["findings", "forwarding_findings"],
    ),
    ("compiled_resources", &["findings"]),
    ("compiled_imports", &["findings"]),
    ("compiled_fallible_methods", &["reviews"]),
    ("compiled_error_conversions", &["findings"]),
    ("compiled_serde_flows", &["findings"]),
    ("lint_inputs", &["findings"]),
];

const GRAPH_DIAGNOSTICS: &[&str] = &[
    "target_runtime",
    "publication_build",
    "web_transport",
    "static_tooling",
];

/// Raw active diagnostic rows, with no inference that the selected search is exhaustive.
#[derive(Default, Serialize)]
struct Rows {
    hard: usize,
    review: usize,
}

impl Rows {
    fn observe(&mut self, severity: &str) -> AnyhowResult<()> {
        match severity {
            "hard" => self.hard += 1,
            "review" => self.review += 1,
            _ => anyhow::bail!("Unexpected active diagnostic severity: {severity}"),
        }
        Ok(())
    }

    fn extend(&mut self, source: &Self) {
        self.hard += source.hard;
        self.review += source.review;
    }
}

#[derive(Default, Serialize)]
struct RuleObservation {
    selected_inspection: bool,
    authored_rows: Rows,
    other_producer_rows: Rows,
    verified_native_sites: usize,
}

#[derive(Serialize)]
struct FamilyReadback {
    coverage: &'static str,
    rules_inspected: Vec<String>,
    authored_rows: Rows,
    other_producer_rows: Rows,
    verified_native_sites: usize,
    rules: BTreeMap<String, RuleObservation>,
}

/// Coverage and active diagnostic counts shared by the two public commands.
#[derive(Serialize)]
pub(super) struct SelectedReadback {
    selection_scope: &'static str,
    family_reports: BTreeMap<&'static str, FamilyReadback>,
    qualified_rule_ids: BTreeSet<String>,
    unqualified_rule_ids: Vec<String>,
    rule_qualification_failures: BTreeMap<String, String>,
    pub(super) missing_full_coverage_proofs: Vec<&'static str>,
}

#[derive(Deserialize)]
struct FixtureRegistry {
    schema_version: u8,
    architecture_rule_cases: Vec<RuleCase>,
    policy_cases: BTreeMap<PathBuf, Fixture>,
}

#[derive(Deserialize)]
struct Fixture {
    kind: String,
    #[serde(default)]
    locked: bool,
}

/// Resolve each isolated fixture with its own lock before starting a full compiler run.
pub(crate) fn locked_fixtures(root: &Path) -> AnyhowResult<()> {
    let registry: FixtureRegistry =
        serde_json::from_slice(&fs::read(checked_path(root, Path::new(FIXTURES))?)?)?;
    let directory = Path::new("ng-gateway-xtask/tests/fixtures/policy");
    let mut selected = BTreeSet::new();
    for (name, case) in registry.policy_cases {
        if !case.locked {
            continue;
        }
        ensure!(
            case.kind == "cargo",
            "Non-Cargo fixture requests a lockfile"
        );
        let project = directory.join(&name);
        let manifest = checked_path(root, &project.join("Cargo.toml"))?;
        let lock = checked_path(root, &project.join("Cargo.lock"))?;
        let before = fs::read(&lock)?;
        let result = Command::new("cargo")
            .current_dir(root)
            .args([
                "metadata",
                "--locked",
                "--format-version=1",
                "--manifest-path",
            ])
            .arg(&manifest)
            .output()
            .with_context(|| format!("Resolve {}", manifest.display()))?;
        ensure!(
            result.status.success(),
            "Locked fixture {} failed: {}",
            name.display(),
            String::from_utf8_lossy(&result.stderr).trim()
        );
        let metadata: Value = serde_json::from_slice(&result.stdout)?;
        let workspace = metadata["workspace_root"]
            .as_str()
            .context("Missing fixture root")?;
        ensure!(
            Some(Path::new(workspace)) == manifest.parent()
                && metadata["workspace_members"]
                    .as_array()
                    .is_some_and(|members| !members.is_empty())
                && !before.is_empty()
                && fs::read(&lock)? == before,
            "Unexpected fixture workspace or changed lock for {}",
            name.display()
        );
        selected.insert(name);
    }
    for required in [
        "RS007/macro_arguments",
        "CT004/serde_flow",
        "CT007/directional_schema",
        "RS004/use_sites",
    ] {
        ensure!(
            selected.contains(Path::new(required)),
            "Missing locked fixture: {required}"
        );
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleCase {
    rules: Vec<String>,
    inputs: Vec<PathBuf>,
    case: CargoCase,
}

/// Keep independently registered policy cases separate from the native boundary inventory.
pub(crate) fn declarations(root: &Path) -> AnyhowResult<BTreeSet<CargoCase>> {
    let registry: FixtureRegistry =
        serde_json::from_slice(&fs::read(checked_path(root, Path::new(FIXTURES))?)?)?;
    let mut cases = BTreeSet::new();
    ensure!(
        registry.schema_version == 1 && !registry.architecture_rule_cases.is_empty(),
        "Empty architecture rule registry"
    );
    for row in registry.architecture_rule_cases {
        ensure!(
            !row.rules.is_empty() && !row.inputs.is_empty() && cases.insert(row.case),
            "Incomplete or repeated independent case"
        );
    }
    Ok(cases)
}

fn qualify_rules(
    root: &Path,
    rules: &BTreeMap<String, RuleObservation>,
    mut qualified: BTreeSet<String>,
    catalogue: Option<&Path>,
) -> AnyhowResult<(BTreeSet<String>, BTreeMap<String, String>)> {
    let registry_path = Path::new(FIXTURES);
    let raw = fs::read(checked_path(root, registry_path)?)?;
    let registry: FixtureRegistry = serde_json::from_slice(&raw)?;
    ensure!(
        registry.schema_version == 1 && !registry.architecture_rule_cases.is_empty(),
        "Missing architecture qualification case declarations"
    );
    let registry_sha256 = hex::encode(Sha256::digest(raw));
    let witnesses = current_tests(root, catalogue)?;
    let compiler = current_compiler(root)?;
    let mut unfinished = BTreeSet::new();
    let mut failures = BTreeMap::new();
    let mut cases = BTreeSet::new();
    for row in registry.architecture_rule_cases {
        ensure!(
            !row.rules.is_empty()
                && row.rules.iter().all(|rule| rules.contains_key(rule))
                && !row.inputs.is_empty()
                && cases.insert(row.case.case.clone()),
            "Invalid or repeated architecture qualification case: {}",
            row.case.case
        );
        let Some(witness) = witnesses.get(&row.case) else {
            failures.insert(
                row.case.case,
                "Exact current Release test did not pass".to_owned(),
            );
            unfinished.extend(row.rules);
            continue;
        };
        let mut inputs = BTreeMap::new();
        inputs.insert(registry_path, registry_sha256.clone());
        for path in &row.inputs {
            let bytes = fs::read(checked_path(root, path)?)?;
            ensure!(
                inputs
                    .insert(path, hex::encode(Sha256::digest(bytes)))
                    .is_none(),
                "Repeated architecture qualification input: {}",
                path.display()
            );
        }
        let inputs = inputs
            .iter()
            .map(|(&path, sha)| (path, sha.as_str()))
            .collect();
        match witness.verify(root, &compiler, &inputs) {
            Ok(()) => qualified.extend(row.rules),
            Err(error) => {
                failures.insert(row.case.case, format!("{error:#}"));
                unfinished.extend(row.rules);
            }
        }
    }
    qualified.retain(|rule| !unfinished.contains(rule));
    Ok((qualified, failures))
}

/// Preserve validated native sites outside the active diagnostics.
pub(super) fn split_verified<'source>(
    findings: &mut Vec<SourceFinding<'source>>,
) -> AnyhowResult<Vec<SourceFinding<'source>>> {
    let (verified, active): (Vec<_>, Vec<_>) = mem::take(findings)
        .into_iter()
        .partition(|entry| entry.finding.severity == "verified");
    ensure!(
        verified
            .iter()
            .all(|entry| entry.finding.rule_id == NATIVE_SAFETY
                && entry.finding.native_item.is_some()),
        "A verified observation has no exact RS007 item",
    );
    *findings = active;
    Ok(verified)
}

fn rows<'a>(object: &'a Value, key: &str) -> AnyhowResult<&'a [Value]> {
    object[key]
        .as_array()
        .map(Vec::as_slice)
        .with_context(|| format!("Selected diagnostic producer omits array {key}"))
}

fn collect_other(
    values: &[Value],
    rules: &mut BTreeMap<String, RuleObservation>,
) -> AnyhowResult<()> {
    for value in values {
        let rule = value["rule_id"]
            .as_str()
            .context("Selected diagnostic omits rule ID")?;
        let severity = value["severity"]
            .as_str()
            .context("Selected diagnostic omits severity")?;
        rules
            .get_mut(rule)
            .with_context(|| format!("Unexpected selected diagnostic rule {rule}"))?
            .other_producer_rows
            .observe(severity)?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct NativeReceiptRow {
    file: PathBuf,
    item: Span,
    sites: usize,
}

/// Pair every separated observation with the native review producer's accepted item.
fn verify_native_observations(report: &Report<'_>, native: &Value) -> AnyhowResult<()> {
    let mut observed = BTreeMap::new();
    for entry in &report.verified_observations {
        let item = entry
            .finding
            .native_item
            .context("Missing native observation item")?;
        *observed
            .entry((entry.file.as_path(), item.byte_start, item.byte_end))
            .or_insert(0) += 1;
    }
    let accepted: Vec<NativeReceiptRow> = serde_json::from_value(native["accepted"].clone())?;
    for item in &accepted {
        let key = (item.file.as_path(), item.item.start, item.item.end);
        ensure!(
            item.sites > 0 && observed.remove(&key) == Some(item.sites),
            "Accepted native item differs from separated observations: {}",
            item.file.display(),
        );
    }
    ensure!(observed.is_empty(), "Unbound verified native observation");
    Ok(())
}

impl SelectedReadback {
    pub(super) fn new(
        root: &Path,
        report: &Report<'_>,
        compiler_rules: BTreeSet<String>,
        catalogue: Option<&Path>,
    ) -> AnyhowResult<Self> {
        let mut rules: BTreeMap<_, _> = FAMILIES
            .into_iter()
            .flat_map(|(prefix, count)| {
                ((if prefix == "FD" { 2 } else { 1 })..=count)
                    .map(move |index| (format!("{prefix}{index:03}"), RuleObservation::default()))
            })
            .collect();
        for rule in &report.rules_inspected {
            rules
                .get_mut(*rule)
                .with_context(|| format!("Unexpected inspected foundation rule {rule}"))?
                .selected_inspection = true;
        }
        for entry in &report.findings {
            let finding = &entry.finding;
            rules
                .get_mut(finding.rule_id)
                .with_context(|| {
                    format!("Unexpected authored foundation rule {}", finding.rule_id)
                })?
                .authored_rows
                .observe(finding.severity)?;
        }
        rules
            .get_mut(NATIVE_SAFETY)
            .context("Missing RS007 rule identity")?
            .verified_native_sites = report.verified_observations.len();

        // Keep producer fields explicit. Mutable cases and receipt registries are not diagnostics.
        let raw = serde_json::to_value(report)?;
        verify_native_observations(report, &raw["native_reviews"])?;
        for (producer, fields) in SELECTED_PRODUCERS {
            let selected = &raw[*producer];
            if !selected.is_null() {
                for field in *fields {
                    collect_other(rows(selected, field)?, &mut rules)?;
                }
            }
        }
        for platform in rows(&raw["dependency_graph"], "platforms")? {
            for name in GRAPH_DIAGNOSTICS {
                collect_other(rows(platform, name)?, &mut rules)?;
            }
        }
        if matches!(
            &report.protocol_boundaries,
            ProtocolBoundaries::Violation { .. }
        ) {
            collect_other(slice::from_ref(&raw["protocol_boundaries"]), &mut rules)?;
        }

        let (qualified_rule_ids, rule_qualification_failures) =
            qualify_rules(root, &rules, compiler_rules, catalogue)?;
        let unqualified_rule_ids: Vec<_> = rules
            .iter()
            .filter(|(id, rule)| !rule.selected_inspection || !qualified_rule_ids.contains(*id))
            .map(|(id, _)| id.clone())
            .collect();
        let missing_full_coverage_proofs: Vec<_> = [
            (
                "canonical_command_source_identity",
                report.semantic_identity.is_none()
                    || report.files_scanned == 0
                    || !report.source_failures.is_empty(),
            ),
            (
                "complete_cargo_unit_and_cfg_inventory",
                report.module_layout.coverage != "complete"
                    || !report.missing_semantic_scopes.is_empty(),
            ),
            (
                "per_rule_positive_negative_and_product_case_terminals",
                !unqualified_rule_ids.is_empty() || !rule_qualification_failures.is_empty(),
            ),
            (
                "generated_layout_and_vendor_patch_provenance",
                report.vendor_sources_pending > 0
                    || report
                        .compiled_native_macros
                        .as_ref()
                        .is_none_or(|macros| macros.has_pending_expansions())
                    || report.module_layout.has_open_generated_sources(),
            ),
            (
                "complete_diagnostic_and_review_reconciliation",
                !report.native_reviews.rejected.is_empty()
                    || !rows(&raw["dependency_graph"], "missing_public_layers")?.is_empty()
                    || !rows(&raw["dependency_graph"], "layers_not_enabled_for_crates_io")?
                        .is_empty()
                    || !matches!(report.public_paths, SourceCheck::Checked { .. })
                    || !matches!(report.test_layout, SourceCheck::Checked { .. }),
            ),
        ]
        .into_iter()
        .filter_map(|(proof, missing)| missing.then_some(proof))
        .collect();
        let mut family_reports = BTreeMap::new();
        for (prefix, count) in FAMILIES {
            let mut family = FamilyReadback {
                coverage: if missing_full_coverage_proofs.is_empty() {
                    "complete"
                } else {
                    "incomplete"
                },
                rules_inspected: Vec::new(),
                authored_rows: Rows::default(),
                other_producer_rows: Rows::default(),
                verified_native_sites: 0,
                rules: BTreeMap::new(),
            };
            for index in (if prefix == "FD" { 2 } else { 1 })..=count {
                let id = format!("{prefix}{index:03}");
                let rule = rules
                    .remove(&id)
                    .context("Missing selected rule identity")?;
                if rule.selected_inspection {
                    family.rules_inspected.push(id.clone());
                }
                family.authored_rows.extend(&rule.authored_rows);
                family.other_producer_rows.extend(&rule.other_producer_rows);
                family.verified_native_sites += rule.verified_native_sites;
                family.rules.insert(id, rule);
            }
            family_reports.insert(prefix, family);
        }

        Ok(Self {
            selection_scope: "authored_and_selected_producer_diagnostic_rows",
            family_reports,
            qualified_rule_ids,
            unqualified_rule_ids,
            rule_qualification_failures,
            missing_full_coverage_proofs,
        })
    }

    /// The normal checks reject Hard findings from both authored and compiled producers.
    pub(super) fn has_hard_findings(&self) -> bool {
        self.family_reports
            .values()
            .any(|family| family.authored_rows.hard + family.other_producer_rows.hard > 0)
    }

    /// The strict audit also refuses unresolved rule reviews.
    pub(super) fn has_reviews(&self) -> bool {
        self.family_reports
            .values()
            .any(|family| family.authored_rows.review + family.other_producer_rows.review > 0)
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> StdResult<()> {
        for (family, result) in &self.family_reports {
            writeln!(output, "{family} {}: {} selected rule IDs, {} authored hard rows, {} other hard rows, {} verified native observations",
                result.coverage, result.rules_inspected.len(), result.authored_rows.hard,
                result.other_producer_rows.hard, result.verified_native_sites)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::locked_fixtures;
    use crate::workspace_root;
    use anyhow::Result as AnyhowResult;

    #[test]
    fn independent_compiler_fixtures_resolve_with_their_original_locks() -> AnyhowResult<()> {
        locked_fixtures(&workspace_root()?)
    }
}
