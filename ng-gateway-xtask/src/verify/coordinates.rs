//! Portable libtest results. No path from a producer machine is an input to replay.
use super::{
    abi::digest,
    bindings::Gate,
    cases::{self, CaseState, Suite},
    evidence::{read_json, Fingerprint},
    foundation,
    terminal::{self, TerminalState},
};
use crate::architecture::authored::{
    coverage,
    native_review::{self, CargoCase},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

fn key(row: &Value) -> AnyhowResult<String> {
    let package = row["package"].as_str().context("Missing Cargo package")?;
    let target = row["target"].as_str().context("Missing Cargo target")?;
    ensure!(
        [package, target]
            .iter()
            .all(|s| !s.is_empty() && !s.contains('/')),
        "Invalid Cargo test owner"
    );
    Ok(format!("{package}/{target}"))
}

fn witnesses(cases: BTreeSet<CargoCase>) -> AnyhowResult<BTreeMap<String, Value>> {
    let mut expected = BTreeMap::new();
    for case in cases {
        let entry = json!(case);
        let id = format!("{}/{}", key(&entry)?, case.case);
        ensure!(
            expected.insert(id, entry).is_none(),
            "Duplicate native coordinate"
        );
    }
    Ok(expected)
}

/// Only the command producer may turn a checked libtest into a portable observation.
pub(super) fn observation(
    declaration: Value,
    artifact: &Value,
    terminal: &Value,
) -> AnyhowResult<Value> {
    Fingerprint::try_from(artifact)?;
    Fingerprint::try_from(terminal)?;
    Ok(
        json!({"state":"PASSED","declaration":declaration,"artifact_sha256":artifact,"terminal_sha256":terminal}),
    )
}

pub(super) fn suite(gate: Gate) -> Option<Suite> {
    match gate {
        Gate::Contracts => Some(Suite::Contracts),
        Gate::Schema => Some(Suite::Schema),
        Gate::System => Some(Suite::Foundation),
        Gate::Architecture | Gate::Audit | Gate::Config | Gate::Performance => None,
    }
}

struct Readback<'a> {
    units: &'a Value,
    terminals: BTreeSet<Fingerprint<'a>>,
}

impl<'a> Readback<'a> {
    fn confirm(
        &mut self,
        proof: &'a Value,
        mut expected: BTreeMap<String, Value>,
        native: bool,
    ) -> AnyhowResult<()> {
        let observed = proof["observations"]
            .as_array()
            .context("Missing libtest coordinates")?;
        ensure!(
            !expected.is_empty()
                && proof["registered"] == expected.len()
                && proof["passed"] == expected.len()
                && observed.len() == expected.len()
                && (!native || proof["pending"] == json!([])),
            "Missing, excessive or failed exact case results"
        );
        for item in observed {
            let declaration = &item["declaration"];
            let owner = key(declaration)?;
            let id = if native {
                format!(
                    "{owner}/{}",
                    declaration["case"]
                        .as_str()
                        .context("Missing native test")?
                )
            } else {
                declaration["id"]
                    .as_str()
                    .context("Missing case ID")?
                    .to_owned()
            };
            ensure!(
                CaseState::deserialize(&item["state"])? == CaseState::Passed
                    && item.as_object().is_some_and(|o| o.len() == 4)
                    && expected.remove(&id).as_ref() == Some(declaration)
                    && Fingerprint::try_from(&item["artifact_sha256"])?
                        == Fingerprint::try_from(&self.units[&owner])?
                    && self
                        .terminals
                        .insert(Fingerprint::try_from(&item["terminal_sha256"])?),
                "Repeated, substituted or unverified libtest result for {id}"
            );
        }
        ensure!(expected.is_empty(), "Missing libtest results");
        Ok(())
    }
}

/// Reconstruct obligations from source registries, not a submitted count or case list.
pub(super) fn verify(root: &Path, result: &Value) -> AnyhowResult<()> {
    let units = &result["release"]["units"];
    ensure!(
        units.as_object().is_some_and(|values| !values.is_empty()
            && values.values().all(|v| Fingerprint::try_from(v).is_ok())),
        "Missing Release test unit hashes"
    );
    let mut readback = Readback {
        units,
        terminals: BTreeSet::new(),
    };
    for command in result["commands"].as_array().context("Missing gates")? {
        let gate = Gate::try_from(command["command"].as_str().context("Unnamed gate")?)?;
        if gate == Gate::System {
            let release = &result["release"];
            foundation::inspect(
                root,
                command,
                &release["cargo_events_sha256"],
                &release["compiled"]["consumer_libraries"],
                &result["toolchain"],
            )?;
        }
        if let Some(suite) = suite(gate) {
            let mut expected = BTreeMap::new();
            for case in cases::registered(suite) {
                ensure!(
                    expected.insert(case.id.clone(), json!(case)).is_none(),
                    "Repeated source test ID"
                );
            }
            readback
                .confirm(&command["cases"], expected, false)
                .with_context(|| format!("Unverified {} cases", gate.name()))?;
        } else {
            ensure!(
                command.get("cases").is_none(),
                "Unregistered case list for {}",
                gate.name()
            );
        }
    }
    let primary = native_review::declarations(root)?;
    let extra = coverage::declarations(root)?;
    ensure!(
        primary.is_disjoint(&extra),
        "An independent rule substituted a native test"
    );
    let native = &result["native_tests"];
    readback
        .confirm(native, witnesses(primary)?, true)
        .context("Unverified native behavior")?;
    readback
        .confirm(&native["rule_qualification"], witnesses(extra)?, true)
        .context("Unverified additional rule witnesses")
}

/// Re-open each libtest terminal while its original streams and executable still exist.
pub(super) fn summarize(gate: Gate, dir: &Path, report: &Value) -> AnyhowResult<Value> {
    let suite = suite(gate).context("Gate has no registered libtest coordinates")?;
    let mut expected = cases::registered(suite)
        .into_iter()
        .map(|case| (case.id.clone(), case))
        .collect::<BTreeMap<_, _>>();
    let rows = report["cases"]
        .as_array()
        .context("Missing executed tests")?;
    ensure!(
        !expected.is_empty() && report["passed"] == expected.len() && rows.len() == expected.len(),
        "Not all registered tests passed"
    );
    let mut observed = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row["id"].as_str().context("No case ID")?;
        let selected = expected.remove(id).context("Repeated or unknown case")?;
        let declaration = json!(selected);
        let file = dir.join(format!("case-{id}")).with_extension("json");
        let record: Value = read_json(&file)?;
        let raw = &record["log"];
        let path = Path::new(raw["path"].as_str().context("Missing exact test log")?);
        ensure!(
            CaseState::deserialize(&row["state"])? == CaseState::Passed
                && declaration
                    .as_object()
                    .context("Invalid test coordinate")?
                    .iter()
                    .all(|(k, v)| row.get(k) == Some(v))
                && TerminalState::read_command(&record)? == TerminalState::Passed
                && record["argv"]
                    == json!([
                        row["artifact"],
                        selected.name,
                        "--exact",
                        "--test-threads=1"
                    ])
                && path == file.with_extension("stdout")
                && raw["sha256"] == digest(path)?
                && cases::passed(&terminal::log(path)?, selected.name),
            "Missing or changed original case {id}"
        );
        observed.push(observation(
            declaration,
            &row["artifact_sha256"],
            &json!(digest(&file)?),
        )?);
    }
    ensure!(expected.is_empty(), "Incomplete registered test set");
    Ok(json!({"registered":observed.len(),"passed":observed.len(),"observations":observed}))
}
