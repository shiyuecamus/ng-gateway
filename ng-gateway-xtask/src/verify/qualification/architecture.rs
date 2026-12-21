//! Independent gate readback. The caller selects the policy before interpreting any label.
use super::{bindings, Coverage, Gate};
use crate::{
    architecture::authored::coverage::{Rows, RuleObservation},
    protocol_boundary::Overview,
    verify::evidence::Fingerprint,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

/// These observations survive retirement of the two large reports.
pub(in crate::verify) const REVIEWS: [(&str, &str); 3] =
    [("FD", "FD004"), ("FD", "FD005"), ("RS", "RS007")];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleReview {
    selected_inspection: bool,
    cases_qualified: bool,
    authored_rows: Rows,
    other_producer_rows: Rows,
    verified_native_sites: usize,
}

/// Both views of one observation must agree on verified native sites. Only
/// the strict audit owns complete rule claims and excludes pending reviews.
pub(super) fn verify_reviews(gate: Gate, input: &Value, rules: &[&str]) -> AnyhowResult<usize> {
    let entries = input
        .as_object()
        .context("Missing architecture rule reviews")?;
    ensure!(
        entries.len() == REVIEWS.len(),
        "Wrong rule review inventory for {gate:?}"
    );
    let mut native = 0;
    for (_, id) in REVIEWS {
        let row: RuleReview = diagnostic_rows(
            entries
                .get(id)
                .with_context(|| format!("Missing {id} review"))?,
        )
        .with_context(|| format!("Invalid {id} review"))?;
        ensure!(
            row.selected_inspection
                && row.cases_qualified
                && (gate != Gate::Audit || rules.binary_search(&id).is_ok())
                && [row.authored_rows, row.other_producer_rows]
                    .iter()
                    .all(|counts| counts.hard == 0 && (gate != Gate::Audit || counts.review == 0))
                && (id == "RS007") == (row.verified_native_sites > 0),
            "Incomplete or inconsistent {gate:?} rule review {id}"
        );
        if id == "RS007" {
            native = row.verified_native_sites;
        }
    }
    Ok(native)
}

/// Only the shared, decision-bearing fields of the producer's two report formats.
#[derive(Deserialize)]
struct Report<'a> {
    suite: &'a str,
    scope: &'a str,
    coverage: Coverage,
    selection_scope: &'a str,
    #[serde(borrow, rename = "authored_source_sha256")]
    _source: Fingerprint<'a>,
    #[serde(borrow)]
    semantic_identity: Compiler<'a>,
    #[serde(borrow)]
    qualified_rule_ids: Vec<&'a str>,
    #[serde(borrow)]
    rules_inspected: Vec<&'a str>,
    #[serde(rename = "source_failures")]
    _failures: [IgnoredAny; 0],
    #[serde(rename = "missing_semantic_scopes")]
    _missing: [IgnoredAny; 0],
    #[serde(rename = "missing_full_coverage_proofs")]
    _unproven: [IgnoredAny; 0],
    #[serde(rename = "unqualified_rule_ids")]
    _unqualified: [IgnoredAny; 0],
    rule_qualification_failures: BTreeMap<&'a str, IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Compiler<'a> {
    #[serde(borrow)]
    compiler_run_sha256: Fingerprint<'a>,
    #[serde(borrow, rename = "semantic_executable_sha256")]
    _analyzer: Fingerprint<'a>,
    #[serde(borrow, rename = "source_manifest_sha256")]
    _manifest: Fingerprint<'a>,
}

#[derive(Deserialize)]
struct Layout {
    coverage: Coverage,
    target_roots: usize,
    source_files: usize,
    named_contexts: usize,
    declarations_resolved: usize,
    #[serde(rename = "findings")]
    _findings: [IgnoredAny; 0],
    #[serde(rename = "deferred")]
    _deferred: [IgnoredAny; 0],
    #[serde(rename = "unreached_sources")]
    _unreached: [IgnoredAny; 0],
}

#[derive(Deserialize)]
struct ContextProof<'a> {
    #[serde(borrow)]
    receipt_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    inference_sha256: Fingerprint<'a>,
}

impl<'a> ContextProof<'a> {
    // The live selection and the portable signature independently check every destination.
    fn read(input: &'a Value) -> AnyhowResult<Self> {
        let proof = Self::deserialize(input).context("Missing compiled source context")?;
        let files = input["resolved"]
            .as_object()
            .context("Missing compiled source file map")?;
        ensure!(
            !files.is_empty()
                && files.iter().all(|(file, observations)| {
                    !file.is_empty()
                        && observations.as_array().is_some_and(|rows| {
                            !rows.is_empty() && rows.iter().all(Value::is_object)
                        })
                }),
            "Empty compiled source context"
        );
        Ok(proof)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Protocol<'a> {
    status: &'a str,
    overview: Overview,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceCheck<'a> {
    status: &'a str,
    count: usize,
}

#[derive(Deserialize)]
struct Ordinary<'a> {
    schema_version: u8,
    files_scanned: usize,
    vendor_sources_pending: usize,
    #[serde(rename = "required_coverage")]
    _required: [IgnoredAny; 0],
    #[serde(borrow)]
    findings: Vec<Finding<'a>>,
}

#[derive(Deserialize)]
struct Finding<'a> {
    rule_id: &'a str,
    severity: &'a str,
}

#[derive(Deserialize)]
struct Audit<'a> {
    require_reviewed: bool,
    #[serde(borrow)]
    required_family_reports: [&'a str; 4],
    #[serde(rename = "authored_reviews")]
    _reviews: [IgnoredAny; 0],
    #[serde(rename = "findings")]
    _findings: [IgnoredAny; 0],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Family<'a> {
    coverage: Coverage,
    #[serde(borrow)]
    rules_inspected: Vec<&'a str>,
    authored_rows: Rows,
    other_producer_rows: Rows,
    verified_native_sites: usize,
    #[serde(rename = "rules")]
    _rules: IgnoredAny,
}

/// Keep the compiled obligations for both Cargo modes separate. Source
/// membership and the full expansions are checked while the originals live.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UseSites<'a> {
    #[serde(borrow)]
    receipt_sha256: Fingerprint<'a>,
    target_roots: usize,
    physical_modules: usize,
    inspected_paths: usize,
    #[serde(rename = "findings")]
    _findings: [IgnoredAny; 0],
}

impl UseSites<'_> {
    fn complete(&self) -> bool {
        self.target_roots != 0 && self.physical_modules != 0 && self.inspected_paths != 0
    }
}

#[derive(Deserialize)]
struct MacroBoundary<'a> {
    scope: &'a str,
    #[serde(
        borrow,
        deserialize_with = "Option::deserialize",
        rename = "receipt_sha256"
    )]
    _receipt: Option<Fingerprint<'a>>,
    #[serde(rename = "pending")]
    _pending: [IgnoredAny; 0],
    #[serde(borrow)]
    test: TestExpansions<'a>,
}

#[derive(Deserialize)]
struct TestExpansions<'a> {
    scope: &'a str,
    #[serde(borrow, rename = "evidence_sha256")]
    _evidence: Fingerprint<'a>,
    #[serde(borrow, rename = "cargo_source_sha256")]
    _source: Fingerprint<'a>,
    #[serde(rename = "unresolved")]
    _unresolved: [IgnoredAny; 0],
    behavior_bound_items: usize,
}

#[derive(Deserialize)]
struct TestExpansion<'a> {
    file: &'a str,
    item: Range<usize>,
    callee: Range<usize>,
    test_selector: &'a str,
    #[serde(borrow)]
    exact_behavior_terminal_sha256: Fingerprint<'a>,
}

impl MacroBoundary<'_> {
    fn complete(&self, confirmed: &[Value]) -> AnyhowResult<bool> {
        if self.scope != "selected_default_production_native_macro"
            || self.test.scope != "selected_test_cfg_native_macro_coordinates"
            || confirmed.is_empty()
        {
            return Ok(false);
        }
        // Multiple assertions in one test share its terminal but not its call site.
        let mut calls = BTreeSet::new();
        let mut owners = BTreeMap::new();
        for raw in confirmed {
            // Serde permits positional tuples for structs and ranges. These
            // two named spans are the identity of the actual invocation.
            ensure!(
                ["item", "callee"]
                    .iter()
                    .all(
                        |field| raw[*field].as_object().is_some_and(|range| range.len() == 2
                            && range.contains_key("start")
                            && range.contains_key("end"))
                    ),
                "Expected named item and callee ranges"
            );
            let fact = TestExpansion::deserialize(raw)?;
            let item = (fact.file, fact.item.start, fact.item.end);
            let behavior = (fact.test_selector, fact.exact_behavior_terminal_sha256);
            if fact.file.is_empty()
                || fact.test_selector.is_empty()
                || fact.callee.is_empty()
                || fact.callee.start < fact.item.start
                || fact.callee.end > fact.item.end
                || !calls.insert((fact.file, fact.callee.start, fact.callee.end))
                || owners
                    .insert(item, behavior)
                    .is_some_and(|old| old != behavior)
            {
                return Ok(false);
            }
        }
        Ok(owners.len() == self.test.behavior_bound_items)
    }
}

/// Serde also accepts positional structs. Both summary and per-rule counters
/// must instead be named records in this JSON contract.
fn diagnostic_rows<'a, T: Deserialize<'a>>(value: &'a Value) -> AnyhowResult<T> {
    ensure!(
        value["authored_rows"].is_object() && value["other_producer_rows"].is_object(),
        "Missing named diagnostic counters"
    );
    Ok(T::deserialize(value)?)
}

/// Validate reviewed rule membership separately from the producer's aggregate counters.
fn rules<'a>(input: &'a Value, gate: Gate, mut report: Report<'a>) -> AnyhowResult<Vec<&'a str>> {
    report.qualified_rule_ids.sort_unstable();
    let qualified = bindings::RULES;
    ensure!(
        report.qualified_rule_ids == qualified,
        "Duplicate or mismatched qualified rule fixtures: missing {:?}, observed {:?}",
        qualified
            .iter()
            .filter(|id| !report.qualified_rule_ids.contains(id))
            .collect::<Vec<_>>(),
        report.qualified_rule_ids
    );
    let inspected = &mut report.rules_inspected;
    inspected.sort_unstable();
    let strict = gate == Gate::Audit;
    let mut reviews = BTreeMap::<&str, usize>::new();
    let families = ["AR", "CT", "FD", "RS"];
    if strict {
        let mut audit =
            Audit::deserialize(input).context("Strict audit has pending or expired reviews")?;
        audit.required_family_reports.sort_unstable();
        ensure!(
            audit.require_reviewed && audit.required_family_reports == families,
            "Strict audit has pending or expired reviews or missing required families"
        );
    } else {
        ensure!(
            input["findings"]
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_object)),
            "Expected named architecture findings"
        );
        let normal = Ordinary::deserialize(input).context("Incomplete architecture report")?;
        ensure!(
            normal.schema_version == 1
                && normal.files_scanned != 0
                && normal.vendor_sources_pending == 0,
            "Unverified architecture source inventory"
        );
        for finding in normal.findings {
            ensure!(
                finding.severity == "review" && inspected.binary_search(&finding.rule_id).is_ok(),
                "Unexpected finding for {}",
                finding.rule_id
            );
            *reviews.entry(finding.rule_id).or_default() += 1;
        }
    }
    // Both lists are ordered. Each approved rule consumes at most one
    // observation. A skipped, duplicate or unknown inspection cannot match.
    let mut selected = inspected.iter().copied().peekable();
    ensure!(
        qualified
            .iter()
            .all(|&id| selected.next_if_eq(&id).is_some()
                || (!strict && id.starts_with("CT") && !matches!(id, "CT004" | "CT005")))
            && selected.next().is_none(),
        "Missing or substituted inspected rules"
    );
    let groups = input["family_reports"]
        .as_object()
        .context("Missing family reports")?;
    ensure!(
        groups.len() == families.len() && families.iter().all(|name| groups.contains_key(*name)),
        "Incomplete {} family reports",
        gate.scope()
    );
    for (prefix, raw) in groups {
        let mut family: Family<'_> =
            diagnostic_rows(raw).with_context(|| format!("Invalid {prefix} family report"))?;
        let members = raw["rules"]
            .as_object()
            .with_context(|| format!("No {prefix} rule observations"))?;
        let summary = [&family.authored_rows, &family.other_producer_rows];
        ensure!(
            family.coverage == Coverage::Complete
                && summary
                    .iter()
                    .all(|r| r.hard == 0 && (!strict || r.review == 0)),
            "{} lacks a complete {prefix} report",
            gate.scope()
        );
        family.rules_inspected.sort_unstable();
        ensure!(
            family.rules_inspected.iter().copied().eq(inspected
                .iter()
                .copied()
                .filter(|id| id.starts_with(prefix)))
                && members.len() == qualified.iter().filter(|id| id.starts_with(prefix)).count(),
            "Invalid {} {prefix} rules",
            if strict {
                "strict audit"
            } else {
                "architecture"
            }
        );
        let mut authored = 0usize;
        let mut other = 0usize;
        let mut sites = 0usize;
        for &id in qualified.iter().filter(|id| id.starts_with(prefix)) {
            let row: RuleObservation = diagnostic_rows(
                members
                    .get(id)
                    .with_context(|| format!("Missing rule {id}"))?,
            )
            .with_context(|| format!("Invalid {prefix} rule {id}"))?;
            ensure!(
                row.selected_inspection == family.rules_inspected.binary_search(&id).is_ok()
                    && row.authored_rows.hard == 0
                    && row.other_producer_rows.hard == 0
                    && row.authored_rows.review == reviews.get(id).copied().unwrap_or(0)
                    && (id == "RS007" || row.verified_native_sites == 0),
                "Inconsistent inspection or findings for {id}"
            );
            authored = authored
                .checked_add(row.authored_rows.review)
                .context("Authored review overflow")?;
            other = other
                .checked_add(row.other_producer_rows.review)
                .context("Producer review overflow")?;
            sites = sites
                .checked_add(row.verified_native_sites)
                .context("Native observation overflow")?;
        }
        ensure!(
            authored == family.authored_rows.review
                && other == family.other_producer_rows.review
                && sites == family.verified_native_sites,
            "Mismatched {prefix} findings and native observations"
        );
    }
    Ok(if strict {
        report.rules_inspected
    } else {
        Vec::new()
    })
}

/// Read one original. Only a strict audit supplies the fixture rule claims.
pub(super) fn review(input: &Value, gate: Gate) -> AnyhowResult<Vec<&str>> {
    ensure!(
        matches!(gate, Gate::Architecture | Gate::Audit),
        "Not an architecture gate"
    );
    let scope = gate.scope();
    ensure!(
        input["semantic_identity"].is_object(),
        "Missing semantic identity"
    );
    let report = Report::deserialize(input)
        .with_context(|| format!("Architecture report has failed or missing checks: {scope}"))?;
    ensure!(
        report.suite == "foundation"
            && report.scope == scope
            && report.coverage == Coverage::Complete
            && report.selection_scope == "authored_and_selected_producer_diagnostic_rows",
        "Incomplete command report: {scope}"
    );
    ensure!(
        report.rule_qualification_failures.is_empty(),
        "Architecture report has failed or missing checks: {scope}"
    );
    let raw = &input["module_layout"];
    let layout = Layout::deserialize(raw).context("Invalid module layout report")?;
    ensure!(
        layout.coverage == Coverage::Complete
            && layout.source_files != 0
            && layout.target_roots != 0
            && layout.named_contexts != 0
            && layout.declarations_resolved != 0,
        "Incomplete module layout report"
    );
    ensure!(
        input["compiled_use_sites"].is_object() && raw["compiled_test_use_sites"].is_object(),
        "Missing use-site evidence"
    );
    let default_sites = UseSites::deserialize(&input["compiled_use_sites"])
        .context("Invalid default use-site evidence")?;
    let test_sites = UseSites::deserialize(&raw["compiled_test_use_sites"])
        .context("Invalid test use-site evidence")?;
    ensure!(
        default_sites.complete()
            && test_sites.complete()
            && default_sites.receipt_sha256 != test_sites.receipt_sha256,
        "Open or substituted use-site evidence"
    );
    let normal = ContextProof::read(&raw["source_bindings"])?;
    let tests = ContextProof::read(&raw["test_source_bindings"])?;
    ensure!(
        normal.inference_sha256 == report.semantic_identity.compiler_run_sha256
            && normal.receipt_sha256 != tests.receipt_sha256
            && normal.inference_sha256 != tests.inference_sha256,
        "Missing or repeated compiled source context"
    );
    ensure!(
        input["compiled_native_macros"]["test"].is_object(),
        "Invalid native macro evidence"
    );
    let macros = MacroBoundary::deserialize(&input["compiled_native_macros"])
        .context("Invalid native macro evidence")?;
    let confirmed = input["compiled_native_macros"]["test"]["confirmed"]
        .as_array()
        .context("Missing native macro evidence")?;
    ensure!(
        macros
            .complete(confirmed)
            .context("Invalid native macro evidence")?,
        "Unresolved native macro evidence"
    );
    ensure!(
        input["protocol_boundaries"]["overview"].is_object(),
        "Missing protocol boundary check"
    );
    let protocols = Protocol::deserialize(&input["protocol_boundaries"])
        .context("Missing protocol boundary check")?;
    ensure!(
        protocols.status == "checked" && protocols.overview.complete(),
        "Failed protocol boundary check"
    );
    for (name, minimum) in [("public_paths", 1), ("test_layout", 0)] {
        ensure!(input[name].is_object(), "Missing or failed {name} check");
        let check = SourceCheck::deserialize(&input[name])
            .with_context(|| format!("Missing or failed {name} check"))?;
        ensure!(
            check.status == "checked" && check.count >= minimum,
            "Missing or failed {name} check"
        );
    }
    rules(input, gate, report)
}
