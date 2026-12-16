//! Join the actual foundation libtests with independent public consumers and ABI probes.
use super::{
    abi, bindings,
    cases::{self, Suite},
    execution::RunContext,
    release::capture::ReleaseSet,
    retired,
};
use crate::package::native::Target;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, path::Path};

const POLICY_TESTS: [(&str, &str); 2] = [
    (
        "delivery-policy-canonical-roundtrip",
        "reply_defaults_extend_stored_policy_without_reducing_ordinary_delivery_capacity",
    ),
    (
        "delivery-policy-rejects-retired-input",
        "obsolete_wire_policies_are_rejected",
    ),
];

fn parser_witnesses(cases: &[Value]) -> AnyhowResult<Value> {
    let mut witnesses = Vec::new();
    let mut identity = None;
    for (id, test) in POLICY_TESTS {
        let mut matched = cases.iter().filter(|case| case["id"] == id);
        let row = matched.next().context("Missing SDK policy parser case")?;
        let current = (&row["artifact"], &row["artifact_sha256"]);
        ensure!(
            matched.next().is_none()
                && row["name"] == test
                && row["package"] == "ng-gateway-sdk"
                && row["target"] == "delivery_policy"
                && row.get("invariant").is_none()
                && identity.is_none_or(|previous| previous == current),
            "Unexpected SDK policy test {id}"
        );
        identity = Some(current);
        witnesses.push(json!({"id":id,"name":test,"state":row["state"],"artifact":row["artifact"],"artifact_sha256":row["artifact_sha256"]}));
    }
    Ok(json!({"scope":"current_sdk_delivery_policy_parser","cases":witnesses}))
}

pub(super) fn measure(
    root: &Path,
    dir: &Path,
    release: &ReleaseSet,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let mut report = cases::measure(Suite::Foundation, dir, release, run)?;
    let cases = report["cases"].as_array().context("No foundation tests")?;
    let invariants = cases
        .iter()
        .filter_map(|row| row["invariant"].as_str())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    ensure!(
        invariants == bindings::invariants(),
        "Incomplete or foreign foundation invariants"
    );
    report["inv11_selected_path_witnesses"] = parser_witnesses(cases)?;
    report["invariants_outside_registry"] = json!([]);
    report["consumer_libraries"] =
        serde_json::to_value(retired::Libraries::capture(root, release)?)?;
    let abi_folder = dir.join("sdk-abi");
    fs::create_dir(&abi_folder)?;
    let events = release.directory.join("cargo-artifacts.stdout");
    match abi::verify(
        root,
        &events,
        &release.roots.intermediates,
        &abi_folder,
        run,
    ) {
        Ok(layout) => report["native_abi_layout"] = layout,
        Err(error) => {
            report["native_abi_remaining"] =
                json!([format!("Current C and Rust ABI layouts: {error:#}")])
        }
    }
    run.check_active()?;
    let paths = dir.join("external-consumers");
    fs::create_dir(&paths)?;
    match retired::compile(root, release, run, &paths) {
        Ok(proof) => report["retired_paths"] = proof,
        Err(error) => {
            report["retired_paths_remaining"] =
                json!([format!("Current external Rust paths: {error:#}")])
        }
    }
    run.check_active()?;
    Ok(report)
}

/// Standalone execution borrows the selected Release. Portable qualification
/// takes the compiler selection from the build, never from the gate itself.
pub(super) fn inspect(
    root: &Path,
    report: &Value,
    events: &Value,
    selected: &Value,
    compiler: &Value,
) -> AnyhowResult<()> {
    let events = events
        .as_str()
        .filter(|s| crate::build_artifacts::is_sha256(s))
        .context("Missing foundation compiler identity")?;
    let libraries =
        retired::Libraries::deserialize(selected).context("Missing foundation libraries")?;
    abi::inspect(
        root,
        &report["native_abi_layout"],
        events,
        &libraries.sdk_hashes()?,
        Target::compiler_host(
            compiler
                .as_str()
                .context("Missing ABI compiler selection")?,
        )?,
    )?;
    libraries.check_consumers(events, &report["retired_paths"])
}
