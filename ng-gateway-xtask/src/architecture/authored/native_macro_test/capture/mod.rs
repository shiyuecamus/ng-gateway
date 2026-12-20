//! Request real native test macro expansions from the current Release compiler graph.
use super::{
    super::{
        inspect,
        native_review::{self, CargoCase},
    },
    upstream_pin,
};
use crate::{
    architecture::{
        semantic_capture::{Capture, Expected},
        semantic_receipt::checked_path,
    },
    verify::{
        abi::digest,
        evidence::{self, read_json},
        execution::RunContext,
        native_cases::reference,
        receipts,
        release::capture::ReleaseSet,
        terminal::TerminalState,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

const FILES: [&str; 10] = [
    "ng-gateway-core/tests/unit/northward/native_observer.rs",
    "ng-gateway-core/tests/unit/southward/native_transport_meter.rs",
    "ng-gateway-native/tests/budget_callbacks.rs",
    "ng-gateway-native/tests/factory_ownership.rs",
    "ng-gateway-native/tests/native_residency.rs",
    "ng-gateway-native/tests/native_snapshot_cache.rs",
    "ng-gateway-sdk/tests/unit/ffi/native_point_patch.rs",
    "ng-gateway-sdk/tests/unit/ffi/native_point_sample.rs",
    "ng-gateway-sdk/tests/unit/ffi/native_scalar.rs",
    "ng-gateway-sdk/tests/unit/ffi/operation.rs",
];

pub(crate) struct Selection {
    pub(crate) inputs: Vec<Value>,
    pub(crate) required: BTreeSet<CargoCase>,
    pub(crate) calls: usize,
}

/// Collect the registered invocations with the same syntax visitor as the authored audit.
pub(crate) fn select(root: &Path) -> AnyhowResult<Selection> {
    let mut owners = native_review::by_owner(root)?;
    let mut required = BTreeSet::new();
    let mut inputs = Vec::new();
    let mut calls = BTreeSet::new();
    for file in FILES {
        let path = Path::new(file);
        let source = fs::read_to_string(checked_path(root, path)?)?;
        let mut queries = vec![json!({"kind":"module_contexts"})];
        for row in inspect(&source, None, None)?.native_macro_candidates {
            let start = row.callee.byte_start;
            let end = row.callee.byte_end;
            ensure!(
                row.native_item.is_some()
                    && row.unsafe_keywords.len() == 1
                    && row.unparsed_inputs.is_empty()
                    && calls.insert((file, start, end)),
                "Invalid or repeated authored macro in {file}"
            );
            queries.push(json!({"kind":"expand_macro","span":{"start":start,"end":end},"native_blocks":true}));
        }
        ensure!(queries.len() > 1, "No selected macro in {file}");
        required.extend(
            owners
                .remove(path)
                .with_context(|| format!("Missing native case owner {file}"))?,
        );
        inputs.push(json!({"file":file,"queries":queries}));
    }
    Ok(Selection {
        inputs,
        required,
        calls: calls.len(),
    })
}

fn bounds(value: &Value) -> AnyhowResult<(u64, u64)> {
    let start = value["start"].as_u64().context("Missing start")?;
    let end = value["end"].as_u64().context("Missing end")?;
    ensure!(start < end, "Inverted or empty macro span");
    Ok((start, end))
}

/// First discover the procedural owners, then request their exact complete expansions.
fn augment(request: &mut Value, report: &Value) -> AnyhowResult<()> {
    for key in [
        "features",
        "target",
        "no_default_features",
        "all_targets",
        "test_cfg",
    ] {
        ensure!(
            request.get(key).is_some_and(|v| report.get(key) == Some(v)),
            "Discovery compiler mode changed at {key}"
        );
    }
    let files = request["files"].as_array_mut().context("Missing queries")?;
    let results = report["files"]
        .as_array()
        .context("Missing compiler results")?;
    ensure!(
        !files.is_empty() && files.len() == results.len(),
        "Incomplete macro discovery"
    );
    for (file, found) in files.iter_mut().zip(results) {
        ensure!(file["file"] == found["file"], "Reordered test macro files");
        let queries = file["queries"]
            .as_array_mut()
            .context("Missing source queries")?;
        let rows = found["results"]
            .as_array()
            .context("Missing discovery results")?;
        ensure!(
            queries.len() == rows.len() && rows.len() > 1 && rows[0]["kind"] == "module_contexts",
            "Missing macro contexts"
        );
        let mut owners = BTreeSet::new();
        for (query, fact) in queries[1..].iter().zip(&rows[1..]) {
            ensure!(
                query["kind"] == "expand_macro"
                    && fact["kind"] == "expanded_macro"
                    && query["span"] == fact["span"],
                "Different macro call site"
            );
            let (start, end) = bounds(&query["span"])?;
            if !fact["attribute_item"].is_null() {
                let (outer, limit) = bounds(&fact["attribute_item"])?;
                ensure!(
                    outer <= start && end <= limit,
                    "Attribute does not enclose its macro argument"
                );
                owners.insert((outer, limit));
            }
        }
        queries.extend(owners.into_iter().map(|(start,end)|json!({"kind":"expand_attribute","span":{"start":start,"end":end},"native_blocks":true})));
    }
    Ok(())
}

/// Select only the registered behavior from the same executable catalogue and Cargo stream.
fn witnesses(
    selection: &Selection,
    catalogue: &Path,
    build: &Value,
    events: &Value,
) -> AnyhowResult<Vec<Value>> {
    let mut records: Value = read_json(catalogue)?;
    ensure!(
        records["schema_version"] == 1 && records["cargo_events"] == *events,
        "Different native Cargo inventory"
    );
    let mut result = BTreeMap::new();
    for entry in records["cases"]
        .as_array_mut()
        .context("Missing native witnesses")?
    {
        let case: CargoCase = serde_json::from_value(entry["declaration"].take())?;
        if selection.required.contains(&case) {
            let witness = entry["witness"].take();
            ensure!(
                witness["case"] == case.case
                    && witness["build"] == *build
                    && result.insert(case, witness).is_none(),
                "Repeated or substituted native behavior"
            );
        }
    }
    ensure!(
        result.keys().eq(selection.required.iter()),
        "Missing required native behavior"
    );
    Ok(result.into_values().collect())
}

/// Feature selection is scoped to the registered test consumers, not the workspace union.
fn mode(selection: &Selection, capture: &Capture) -> AnyhowResult<BTreeSet<String>> {
    let mut features = BTreeSet::from(["serde_json/arbitrary_precision".to_owned()]);
    for row in &selection.required {
        let name = row.source.to_str().context("Invalid native source")?;
        let unit = &capture.layout.identity["test_units"][name];
        ensure!(
            unit["package"] == row.package && unit["target"] == row.target,
            "Wrong native root {name}"
        );
        let enabled = capture
            .layout
            .unit_features
            .get(&row.source)
            .context("Missing native features")?;
        features.extend(enabled.iter().map(|name| format!("{}/{name}", row.package)));
    }
    Ok(features)
}

pub(crate) fn collect(
    root: &Path,
    release: &ReleaseSet,
    run: &RunContext,
    capture: &Capture,
    catalogue: &Path,
    dir: &Path,
) -> AnyhowResult<(PathBuf, Value)> {
    let build = reference(root, &release.directory.join("build-receipt.json"))?;
    let events = reference(root, &release.directory.join("cargo-artifacts.stdout"))?;
    let source = reference(root, &capture.directory.join("workspace-inputs.json"))?;
    ensure!(
        build["sha256"] == release.identity["receipt_sha256"]
            && events["sha256"] == release.identity["cargo_events_sha256"],
        "Changed Release while collecting native macros"
    );
    let selected = select(root)?;
    let behavior = witnesses(&selected, catalogue, &build, &events)?;
    let features = mode(&selected, capture)?;
    let mut request = json!({"workspace":root,"target":null,"features":features,"no_default_features":false,
        "all_targets":true,"test_cfg":true,"files":selected.inputs});
    let discovery = dir.join("attribute-discovery");
    fs::create_dir(&discovery)?;
    let analyzer = &capture.analyzer;
    let query = |folder: &Path, request: &Value| -> AnyhowResult<Value> {
        analyzer.current()?;
        let path = folder.join("request.json");
        receipts::terminal(&path, request)?;
        let command = analyzer.workspace(root, &release.roots.intermediates)?;
        let result = analyzer.analyze(
            run,
            command,
            &folder.join("macro"),
            request,
            Expected::Complete,
        )?;
        let proof: Value = read_json(&folder.join("macro.terminal.json"))?;
        ensure!(
            proof["request_sha256"] == digest(&path)?
                && proof["log"]["sha256"] == digest(&folder.join("macro.stdout"))?,
            "Native analysis input or output substituted"
        );
        Ok(result)
    };
    let probe = query(&discovery, &request)?;
    augment(&mut request, &probe)?;
    upstream_pin::capture(
        root,
        dir,
        release.manifest["toolchain"]
            .as_str()
            .context("No compiler")?,
        run,
    )?;
    query(dir, &request)?;
    analyzer.current()?;
    release.verify(&BTreeMap::new())?;
    let index = dir.join("native-test-macros.json");
    let envelope = json!({"schema_version":2,"build":build,"cargo_events":events,
        "cargo_terminal":reference(root,&release.directory.join("cargo-terminal.json"))?,
        "workspace_tests":reference(root,&release.directory.join("workspace-tests.json"))?,
        "semantic_tool":reference(root,&analyzer.executable)?,"request":reference(root,&dir.join("request.json"))?,
        "semantic_terminal":reference(root,&dir.join("macro.terminal.json"))?,"raw":reference(root,&dir.join("macro.stdout"))?,
        "source_manifest":source,"behavior":behavior});
    receipts::terminal(&index, &envelope)?;
    let report = json!({"state":TerminalState::Passed,"files":selected.inputs.len(),"macro_calls":selected.calls,
        "behavior_cases":behavior.len(),"evidence_sha256":digest(&index)?,
        "source_queries":selected.inputs,"behavior":selected.required,"request_sha256":envelope["request"]["sha256"],
        "output_sha256":envelope["raw"]["sha256"],"cargo_events_sha256":events["sha256"]});
    Ok((index, report))
}

/// Recompute the source owner and behavior inventory during both local replay and remote signoff.
pub(crate) fn verify(root: &Path, proof: &Value, events: &Value) -> AnyhowResult<()> {
    let selected = select(root)?;
    ensure!(
        TerminalState::deserialize(&proof["state"])? == TerminalState::Passed
            && !selected.inputs.is_empty()
            && !selected.required.is_empty()
            && selected.calls > 0
            && proof["files"] == selected.inputs.len()
            && proof["source_queries"] == json!(selected.inputs)
            && proof["macro_calls"] == selected.calls
            && proof["behavior_cases"] == selected.required.len()
            && proof["behavior"] == json!(selected.required)
            && proof["cargo_events_sha256"] == *events
            && ["request_sha256", "output_sha256", "evidence_sha256"]
                .iter()
                .all(|&key| evidence::valid_hash(&proof[key])),
        "Native macro, invocation or behavior coverage differs from the current sources"
    );
    Ok(())
}

#[cfg(test)]
#[path = "../../../../../tests/unit/macro_capture.rs"]
mod tests;
