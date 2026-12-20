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
    observation::Clock,
    reference::{self, DirtyBaseline, Scope, Shape},
    retained::Replay,
    rounds::Experiment,
    staging::catalog,
    trials::Physical,
    workbook::Batch,
    Role,
};
use crate::verify::{
    evidence::Fingerprint, execution::RunContext, release::inputs::Inputs,
    system::inputs::ContextInputs, terminal::TerminalState, Comparison, Performance,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    mem::replace,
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

/// A retained failure can release exactly one slot. The trace identities remain borrowed
/// from that original until the new cohort has been checked and the failure republished.
pub(super) struct Rejected<'a> {
    pub(super) row: &'a Value,
    index: usize,
    observed: Series<'a>,
}

#[derive(Deserialize)]
struct Trial<'a> {
    state: TerminalState,
    exit_code: i32,
    #[serde(borrow)]
    execution: Clock<'a>,
    #[serde(borrow)]
    ingress_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    dirty_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    broker_sha256: Fingerprint<'a>,
}

#[derive(Deserialize)]
struct Pair {
    pair: usize,
    attempt: usize,
    order: [Role; 2],
    thermal_match: bool,
}

struct Series<'a> {
    traces: BTreeSet<Fingerprint<'a>>,
    start: u64,
    end: u64,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Rejected,
    Replacement,
}

impl<'a> Series<'a> {
    fn read(row: &'a Value, phase: Phase) -> AnyhowResult<Self> {
        let replacement = phase == Phase::Replacement;
        let pairs = row["pairs"].as_array().context("Missing lifecycle pairs")?;
        let matched = if replacement {
            PAIRS
        } else {
            pairs.len().saturating_sub(1)
        };
        ensure!(
            Shape::deserialize(row)? == FAILED
                && DirtyBaseline::deserialize(&row["baseline_variant"])? == DirtyBaseline::Original
                && bool::deserialize(&row["complete"])? == replacement
                && usize::deserialize(&row["thermally_matched_pairs"])? == matched
                && (1..=PAIRS).contains(&pairs.len())
                && (!replacement || pairs.len() == PAIRS)
                && [
                    "candidate_rounds",
                    "baseline_status",
                    "resumption",
                    "retained_fixed",
                    Admission::Collector.field(),
                    Admission::Silence.field()
                ]
                .iter()
                .all(|key| row.get(*key).is_none()),
            "Only the original fixed dirty lifecycle cohort can be recovered"
        );
        let mut traces = BTreeSet::new();
        let mut start = None;
        let mut end = 0;
        for (i, raw) in pairs.iter().enumerate() {
            let pair = Pair::deserialize(raw)?;
            let results = raw["results"]
                .as_object()
                .context("Missing lifecycle roles")?;
            let failure = !replacement && i + 1 == pairs.len();
            ensure!(
                pair.pair == i + 1
                    && pair.order == Role::order(i + 1)
                    && pair.attempt == 1
                    && pair.thermal_match != failure
                    && results.len() == 2,
                "Wrong lifecycle pair order, temperature or roster"
            );
            for role in pair.order {
                let side = results.get(role.name()).context("Missing measured role")?;
                let trial = Trial::deserialize(side)?;
                let clock = trial.execution;
                ensure!(
                    clock.start_ns >= end
                        && clock.end_ns > clock.start_ns
                        && trial.exit_code == 0
                        && [
                            clock.terminal_sha256,
                            trial.ingress_sha256,
                            trial.dirty_sha256,
                            trial.broker_sha256
                        ]
                        .into_iter()
                        .all(|sha| traces.insert(sha)),
                    "Failed process or overlapping, missing or reused lifecycle evidence"
                );
                start.get_or_insert(clock.start_ns);
                end = clock.end_ns;
                if failure && role == Role::Baseline {
                    let raw = &side["raw_sha256"];
                    ensure!(
                        trial.state == TerminalState::Failed
                            && Admission::Collector.admitted(side)
                            && side["source_sha256"] == reference::OBSERVED
                            && Fingerprint::try_from(&raw["terminal.json"])?
                                == clock.terminal_sha256
                            && Fingerprint::try_from(&raw["ingress.tsv"])? == trial.ingress_sha256
                            && traces.insert(Fingerprint::try_from(&raw["relay-terminal.json"])?),
                        "Not an original measured collector failure"
                    );
                } else {
                    ensure!(
                        trial.state == TerminalState::Passed,
                        "Failed candidate or unrelated lifecycle fault"
                    );
                }
            }
        }
        Ok(Self {
            traces,
            start: start.context("No original cohort")?,
            end,
        })
    }
}

pub(super) fn failed_coordinate(data: &Value) -> AnyhowResult<Rejected<'_>> {
    ensure!(
        !bool::deserialize(&data["complete"])?,
        "Cannot replay a completed comparison"
    );
    let rows = data["observations"]
        .as_array()
        .context("No original change windows")?;
    let mut rejected = None;
    for (index, row) in rows.iter().enumerate() {
        if !bool::deserialize(&row["complete"])? {
            ensure!(
                rejected.is_none(),
                "Multiple rejected lifecycle coordinates"
            );
            rejected = Some(Rejected {
                row,
                index,
                observed: Series::read(row, Phase::Rejected)?,
            });
        }
    }
    rejected.context("No rejected lifecycle window")
}

pub(super) const COLLECTOR_FAILURE: &str =
    "Original frozen reference had a measured collector failure";

fn disjoint(original: &Rejected<'_>, fresh: &Value, outer_end: u64) -> AnyhowResult<()> {
    let next = Series::read(fresh, Phase::Replacement)?;
    ensure!(
        original.observed.end <= outer_end
            && outer_end <= next.start
            && original.observed.traces.is_disjoint(&next.traces),
        "The continuation overlaps or reuses an earlier observation"
    );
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
    let mut original = Original::read(root, original, &runtime, scope)?;
    ensure!(
        !fresh.starts_with(&original.worker) && !original.worker.starts_with(fresh),
        "Overlapping retained worker"
    );
    // Move the decoded report after authentication. The held input files remain read-only.
    let mut report = original.report.take();
    let held = &original.worker;
    let prior = coverage::unaffected(root, &matrix, &report["host_measurements"])?;
    ensure!(
        original.interval.start <= prior.observed.start
            && prior.observed.end <= original.interval.end,
        "Rejected measurements escaped the worker"
    );
    let input = Batch::retained(
        &held.join("workbooks/workbooks"),
        &matrix.inputs,
        &report["workbooks"],
        report["toolchain"]
            .as_str()
            .context("No retained toolchain")?,
    )?;
    let cohort = Cohort::retained(root, &held.join("assembly"), &matrix, &report["assembly"])?;
    let fixed = Physical::open(root, &input, scope, &runtime.modbus, &runtime.validator)?;
    let controller = Experiment {
        physical: &fixed,
        peer: &original.peer,
        matrix: &matrix,
        cohort: &cohort,
    };
    let mut replay = Replay::from_start(original.interval.start);
    let verified = replay.all(&controller, &held.join("measurements"), &report)?;
    ensure!(
        replay.end() <= original.interval.end,
        "Prior role survived the original outer process"
    );
    original.verify()?;
    runtime.verify(root, scope)?;
    scope.check_active()?;
    let directory = TempBuilder::new()
        .prefix("lifecycle-performance-")
        .tempdir_in(fresh)?;
    let result = (|| -> AnyhowResult<Value> {
        let area = directory.path().join(FAILED.label());
        let new = controller.complete_replacement(&area, FAILED)?;
        disjoint(&prior, &new, original.end)?;
        let coordinate = Coordinate::Broker(Workload::Dirty(FAILED));
        replay.coordinate(&controller, &area, coordinate, &new)?;
        Ok(new)
    })();
    let new = match (result, directory.close()) {
        (Ok(value), Ok(())) => value,
        (Err(primary), Err(close)) => {
            return Err(primary).context(format!("Cannot release continuation: {close}"))
        }
        (Err(e), _) => return Err(e),
        (_, Err(e)) => return Err(e.into()),
    };
    let index = prior.index;
    runtime.verify(root, scope)?;
    ensure!(
        cohort.proof()? == report["assembly"],
        "Changed historical artifacts after recovery"
    );
    let summary = &mut report["host_measurements"];
    let slot = summary["dirty"]["observations"]
        .as_array_mut()
        .and_then(|rows| rows.get_mut(index))
        .context("Lost lifecycle coordinate")?;
    let rejected = replace(slot, new);
    summary["dirty"]["complete"] = json!(true);
    coverage::verify(root, &matrix, summary)?;
    let mut diagnostic = json!({"mode":"lifecycle_recovery","formal_acceptance":false,"original":original.verify()?});
    diagnostic["replayed_original_groups"] = verified;
    diagnostic["rejected"] = rejected;
    diagnostic["replacement"] = summary["dirty"]["observations"][index].take();
    Ok(diagnostic)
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
