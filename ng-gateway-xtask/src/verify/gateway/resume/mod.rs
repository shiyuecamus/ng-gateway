//! Explicit historical diagnostics and the one authorized lifecycle continuation.
mod gate;

use self::gate::Original;
use super::{
    attempts::{Admission, PAIRS},
    cohort::Cohort,
    coverage,
    history::Archive,
    matrix::{Coordinate, Matrix},
    mqtt::Workload,
    reference::{self, DirtyBaseline, Scope, Shape},
    retained::Replay,
    rounds::Experiment,
    staging::catalog,
    trials::{count, Physical},
    workbook::Batch,
    Role,
};
use crate::verify::{
    evidence::valid_hash, execution::RunContext, peer::Peer, release::inputs::Inputs,
    system::inputs::ContextInputs, Comparison, Performance,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};
use tempfile::Builder as TempBuilder;

const MODBUS: &str = "NG_GATEWAY_MODBUS_PAIR_RECEIPT";
const PREPARATION: &str = "NG_GATEWAY_COLLECTION_PREPARE_RECEIPT";
const RESUME: &str = "NG_GATEWAY_COMPARISON_RESUME_FROM";
const WORKER: &str = "NG_GATEWAY_CURRENT_WORKER_ROOT";
const ZERO: &str = "NG_GATEWAY_CURRENT_ZERO_100000";
const FIXED: &str = "NG_GATEWAY_CURRENT_FIXED_OBSERVATIONS";

pub(super) enum Receipt {
    Modbus,
    Preparation,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::verify) enum Request {
    Current,
    Modbus(PathBuf),
    Preparation(PathBuf),
    Lifecycle { original: PathBuf, fresh: PathBuf },
}

#[derive(Clone, Copy)]
enum Entry {
    Formal,
    Diagnostic(Performance, Option<Comparison>),
}

impl Entry {
    fn resolve(self, get: impl Fn(&str) -> Option<OsString>) -> AnyhowResult<Request> {
        ensure!(
            get(ZERO).is_none() && get(FIXED).is_none(),
            "Historical measurements cannot supply an active window"
        );
        let path = |name: &str| -> AnyhowResult<Option<PathBuf>> {
            get(name)
                .map(|value| {
                    ensure!(!value.is_empty(), "Empty measurement input {name}");
                    Ok(PathBuf::from(value))
                })
                .transpose()
        };
        let inputs = (
            path(MODBUS)?,
            path(PREPARATION)?,
            path(RESUME)?,
            path(WORKER)?,
        );
        if matches!(inputs, (None, None, None, None)) {
            return Ok(Request::Current);
        }
        let Self::Diagnostic(Performance::Gateway, Some(contract)) = self else {
            anyhow::bail!(
                "Historical inputs cannot alter a qualification job, signoff or combined run"
            );
        };
        match inputs {
            (Some(receipt), None, None, None)
                if matches!(contract, Comparison::Foundation | Comparison::Lifecycle) =>
            {
                Ok(Request::Modbus(receipt))
            }
            (None, Some(receipt), None, None) if contract != Comparison::Delivery => {
                Ok(Request::Preparation(receipt))
            }
            (None, None, Some(original), Some(fresh)) if contract == Comparison::Lifecycle => {
                ensure!(
                    original.is_absolute()
                        && fresh.is_absolute()
                        && !fresh.starts_with(&original)
                        && !original.starts_with(&fresh),
                    "Overlapping lifecycle input or output"
                );
                Ok(Request::Lifecycle { original, fresh })
            }
            _ => anyhow::bail!("Unknown, mixed or incomplete replay sources"),
        }
    }
}

pub(in crate::verify) fn formal() -> AnyhowResult<()> {
    Entry::Formal.resolve(|name| env::var_os(name))?;
    Ok(())
}

pub(in crate::verify) fn request(
    mode: Performance,
    suite: Option<Comparison>,
) -> AnyhowResult<Request> {
    Entry::Diagnostic(mode, suite).resolve(|name| env::var_os(name))
}

const FAILED: Shape = Shape {
    scope: Scope::FixedDirty,
    points: 1000,
    changed: 100,
};

/// Lifecycle never replaces an isolated pair at this coordinate. The complete rejected
/// run is a prerequisite for any subsequent diagnostic and has no effect on the score.
pub(super) fn lifecycle_fault(suite: Comparison, shape: Shape) -> bool {
    suite == Comparison::Lifecycle && shape == FAILED
}

pub(super) fn failed_coordinate(data: &Value) -> AnyhowResult<&Value> {
    let rows = data["observations"]
        .as_array()
        .context("No original change windows")?;
    let mut missing = rows.iter().filter(|row| row["complete"] != true);
    let lost = missing.next().context("No rejected lifecycle window")?;
    ensure!(
        data["complete"] == false
            && missing.next().is_none()
            && lost["complete"] == false
            && Shape::deserialize(lost)? == FAILED
            && lost["baseline_variant"] == "baseline"
            && lost.get("candidate_rounds").is_none()
            && lost.get("baseline_status").is_none()
            && [Admission::Collector, Admission::Silence]
                .iter()
                .all(|reason| lost.get(reason.field()).is_none()),
        "Only the rejected original 1000/100 lifecycle cohort may be continued"
    );
    let pairs = lost["pairs"]
        .as_array()
        .context("No rejected original cohort")?;
    ensure!(
        (1..=PAIRS).contains(&pairs.len()),
        "Unexpected failed cohort size"
    );
    let mut last = 0;
    let mut observed = BTreeSet::new();
    for (i, pair) in pairs.iter().enumerate() {
        let order = Role::order(i + 1);
        ensure!(
            pair["pair"] == i + 1
                && pair["order"] == json!(order)
                && pair["attempt"] == 1
                && pair["results"].as_object().is_some_and(|s| s.len() == 2),
            "Altered failed cohort order"
        );
        for role in order {
            let side = &pair["results"][role.name()];
            let terminal = &side["execution"];
            let start = count(&terminal["start_ns"])?;
            let end = count(&terminal["end_ns"])?;
            ensure!(
                start >= last
                    && end > start
                    && valid_hash(&terminal["terminal_sha256"])
                    && observed.insert(
                        terminal["terminal_sha256"]
                            .as_str()
                            .context("No original process digest")?
                    ),
                "Overlapping, repeated or missing original lifecycle window"
            );
            last = end;
            if role == Role::Baseline && i + 1 == pairs.len() {
                ensure!(
                    Admission::Collector.admitted(side)
                        && side["detail"] == COLLECTOR_FAILURE
                        && side["source_sha256"] == reference::OBSERVED
                        && side["raw_sha256"]["terminal.json"] == terminal["terminal_sha256"],
                    "Not an original measured collector failure"
                );
            } else {
                ensure!(
                    side["state"] == "PASSED" && side["exit_code"] == 0,
                    "Original lifecycle cohort failed on another side"
                );
            }
        }
    }
    Ok(lost)
}

pub(super) const COLLECTOR_FAILURE: &str =
    "Original frozen reference had a measured collector failure";

fn disjoint(original: &Value, fresh: &Value, outer_end: u64) -> AnyhowResult<()> {
    ensure!(
        Shape::deserialize(fresh)? == FAILED
            && fresh["complete"] == true
            && fresh["baseline_variant"] == "baseline"
            && fresh["thermally_matched_pairs"] == PAIRS,
        "Missing full new cohort"
    );
    let mut unique = BTreeSet::new();
    let mut end = 0;
    for (new, part) in [(false, original), (true, fresh)] {
        let rows = part["pairs"]
            .as_array()
            .context("No recorded observations")?;
        if new {
            ensure!(
                rows.len() == PAIRS && end <= outer_end,
                "Original receipt overlaps continuation"
            );
            end = outer_end;
        }
        for (i, row) in rows.iter().enumerate() {
            let order = Role::order(i + 1);
            ensure!(
                row["pair"] == i + 1 && row["order"] == json!(order) && row["attempt"] == 1,
                "Changed resumed pair order"
            );
            for role in order {
                let side = &row["results"][role.name()];
                let term = &side["execution"];
                let start = count(&term["start_ns"])?;
                ensure!(
                    start >= end
                        && count(&term["end_ns"])? > start
                        && (!new || side["state"] == "PASSED" && side["exit_code"] == 0),
                    "Unsuccessful, missing or overlapping new observation"
                );
                end = count(&term["end_ns"])?;
                let traces = if side["state"] == "FAILED" {
                    [
                        &term["terminal_sha256"],
                        &side["raw_sha256"]["ingress.tsv"],
                        &side["raw_sha256"]["relay-terminal.json"],
                    ]
                } else {
                    [
                        &term["terminal_sha256"],
                        &side["ingress_sha256"],
                        &side["broker_sha256"],
                    ]
                };
                for sha in traces {
                    ensure!(
                        valid_hash(sha)
                            && unique.insert(sha.as_str().context("Missing original digest")?),
                        "The continuation borrowed an existing observation"
                    );
                }
            }
        }
    }
    Ok(())
}

fn held(root: &Path, original: &Path, fresh: &Path, scope: &RunContext) -> AnyhowResult<Value> {
    let target = root.join("target");
    ensure!(
        target.canonicalize()? == target
            && original.starts_with(&target)
            && original != target
            && original.is_dir()
            && original.canonicalize()? == original
            && fresh.starts_with(&target)
            && fresh != target
            && fresh.is_dir()
            && fresh.canonicalize()? == fresh
            && fresh.read_dir()?.next().is_none(),
        "Continuation requires the held original and an empty owned worker root"
    );
    let matrix = Matrix::read(root, Comparison::Lifecycle)?;
    let runtime = ContextInputs::capture(root, scope)?;
    let original = Original::read(root, original, &matrix, &runtime, scope)?;
    let report = &original.report;
    let held = &original.worker;
    let input = Batch::retained(
        &held.join("workbooks/workbooks"),
        &matrix.inputs,
        &report["workbooks"],
        report["toolchain"]
            .as_str()
            .context("No retained toolchain")?,
    )?;
    let cohort = Cohort::retained(root, &held.join("assembly"), &matrix, &report["assembly"])?;
    let peer = Peer::retained(
        held,
        report["observer_sha256"]
            .as_str()
            .context("No retained relay")?,
    )?;
    let fixed = Physical::open(root, &input, scope, &runtime.modbus, &runtime.validator)?;
    let controller = Experiment {
        physical: &fixed,
        peer: &peer,
        matrix: &matrix,
        cohort: &cohort,
    };
    let mut replay = Replay::default();
    let verified = replay.all(&controller, &held.join("measurements"), report)?;
    ensure!(
        replay.end() <= original.end,
        "Prior role survived the original outer process"
    );
    let prior = failed_coordinate(&report["host_measurements"]["dirty"])?;
    original.verify()?;
    runtime.verify(root, scope)?;
    scope.check_active()?;
    let directory = TempBuilder::new()
        .prefix("lifecycle-performance-")
        .tempdir_in(fresh)?;
    let result = (|| {
        let area = directory.path().join(FAILED.label());
        let new = controller.complete_replacement(&area, FAILED)?;
        disjoint(prior, &new, original.end)?;
        let coordinate = Coordinate::Broker(Workload::Dirty(FAILED));
        replay.coordinate(&controller, &area, coordinate, &new)?;
        let assignment = DirtyBaseline::select("lifecycle", &new)?;
        assignment.verify(root, &report["host_measurements"]["dirty"], &new)?;
        let mut summary = report["host_measurements"].clone();
        let rows = summary["dirty"]["observations"]
            .as_array_mut()
            .context("Missing original changes")?;
        let selected = rows
            .iter_mut()
            .find(|r| Shape::deserialize(&**r).is_ok_and(|s| s == FAILED))
            .context("Lost lifecycle coordinate")?;
        *selected = new.clone();
        summary["dirty"]["complete"] = json!(true);
        coverage::verify(root, &matrix, &summary)?;
        runtime.verify(root, scope)?;
        ensure!(
            cohort.proof()? == report["assembly"],
            "Changed historical artifacts after recovery"
        );
        peer.verified()?;
        let evidence = original.verify()?;
        Ok(
            json!({"mode":"lifecycle_recovery","formal_acceptance":false,"original":evidence,
            "replayed_original_groups":verified,"rejected":prior,"replacement":new}),
        )
    })();
    match (result, directory.close()) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(primary), Err(close)) => {
            Err(primary).context(format!("Cannot release continuation: {close}"))
        }
        (Err(e), _) => Err(e),
        (_, Err(e)) => Err(e.into()),
    }
}

impl Request {
    pub(in crate::verify) fn replay(self) -> AnyhowResult<()> {
        let root = crate::workspace_root()?.canonicalize()?;
        let scope = RunContext::install()?;
        let report = match self {
            Self::Current => anyhow::bail!("A live comparison is not a replay"),
            Self::Lifecycle { original, fresh } => held(&root, &original, &fresh, &scope)?,
            Self::Modbus(ref file) | Self::Preparation(ref file) => {
                let method = if matches!(self, Self::Modbus(_)) {
                    Receipt::Modbus
                } else {
                    Receipt::Preparation
                };
                let inputs = Inputs::capture(&root, &scope)?;
                let archive = Archive {
                    root: &root,
                    inputs: &inputs,
                    policy: catalog::policy(&root)?,
                    run: &scope,
                };
                let replay = archive.diagnostic(file, method)?;
                ensure!(
                    Inputs::capture(&root, &scope)? == inputs,
                    "Inputs changed during diagnostic replay"
                );
                replay
            }
        };
        scope.check_active()?;
        println!("{}", serde_json::to_string(&report)?);
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/lifecycle_resume.rs"]
mod tests;
