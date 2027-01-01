//! One short-lived owner of the selected case assembly and each live system observation.
use super::{acquisition, cohort::Native, compiler::compilation, delivery, inputs::ContextInputs};
use crate::{
    package::native::Target,
    sdk::staging::Published,
    verify::{
        abi::digest,
        cases::{self, CaseState, Suite},
        evidence::read_json,
        execution::{storage::Scratch, ProcessOutcome, RunContext},
        lifecycle::{
            self,
            manager::{Manager, Resolved},
        },
        peer::Peer,
        peers::{prepare::References, Audience},
        receipts,
        release::{
            capture::{ReleaseSet, Selection},
            inputs::Inputs,
        },
        schema_probe::SchemaProbe,
        terminal::{self, ExitPolicy, TerminalState},
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(test)]
#[path = "../../../../tests/unit/system_report.rs"]
mod tests;

/// A fresh qualification never depends on display history or an existing results folder.
pub(in crate::verify) fn publication(root: &Path, owner: &str) -> AnyhowResult<PathBuf> {
    ensure!(
        matches!(
            owner,
            "collection-system" | "delivery-system" | "lifecycle-system" | "browser"
        ),
        "Unknown report owner"
    );
    let mut dir = root.join("ng-gateway-xtask/verification");
    ensure!(
        dir.canonicalize()? == dir && dir.is_dir(),
        "Invalid verification directory"
    );
    for component in ["results", owner] {
        dir.push(component);
        if !dir.try_exists()? {
            fs::create_dir(&dir)?;
        }
        ensure!(
            dir.symlink_metadata()?.is_dir() && dir.canonicalize()? == dir,
            "Redirected system report directory"
        );
    }
    let path = dir.join("current-results.json");
    receipts::check_destination(&path)?;
    Ok(path)
}

const CASE_TIMEOUT: Duration = Duration::from_secs(2400);

pub(in crate::verify) struct SystemRun<'a> {
    pub(in crate::verify) root: &'a Path,
    pub(in crate::verify) work: PathBuf,
    pub(in crate::verify) inputs: ContextInputs,
    pub(in crate::verify) host: Native,
    pub(in crate::verify) peer: Peer,
    pub(in crate::verify) scope: &'a RunContext,
    pub(in crate::verify) release: ReleaseSet,
    pub(in crate::verify) references: Option<References>,
}

pub(in crate::verify) fn owner(suite: Suite) -> AnyhowResult<(&'static str, Option<Audience>)> {
    match suite {
        Suite::Lifecycle => Ok(("lifecycle", None)),
        Suite::Delivery => Ok(("delivery", Some(Audience::Delivery))),
        Suite::Collection => Ok(("collection", Some(Audience::Collection))),
        Suite::Contracts | Suite::Schema | Suite::Foundation => {
            anyhow::bail!("Expected an external system suite")
        }
    }
}

fn components(report: &mut Value, work: &Path) -> AnyhowResult<()> {
    let cases = report["cases"]
        .as_array()
        .context("Missing compiled system cases")?;
    let mut observed = Map::new();
    let mut failures = Map::new();
    for case in cases {
        let id = case["id"].as_str().context("No case ID")?;
        let mut item = case.clone();
        let path = work.join(format!("case-{id}")).with_extension("json");
        let state = CaseState::deserialize(&case["state"])?;
        if state != CaseState::Passed {
            failures.insert(id.to_owned(), case["state"].clone());
        }
        if path.try_exists()? {
            let command: ProcessOutcome = read_json(&path)?;
            let executable = case["artifact"].as_str().context("No test program")?;
            let test = case["name"].as_str().context("Missing case name")?;
            let (stdout, _) = command.original_logs(&work.join(format!("case-{id}")))?;
            if state == CaseState::Passed {
                command.successful_case(executable, id, test)?;
                ensure!(
                    cases::passed(&terminal::log(&stdout.path)?, test),
                    "No actual successful case {id}"
                );
            } else {
                ensure!(
                    command.argv == [executable, test, "--exact", "--test-threads=1"]
                        && command.state == command.facts.verdict(ExitPolicy::Command)?
                        && if command.state == TerminalState::Passed {
                            state == CaseState::NoPass
                                && !cases::passed(&terminal::log(&stdout.path)?, test)
                        } else {
                            state == CaseState::from(command.state)
                        },
                    "Unbound system process {id}"
                );
            }
            item["process"] = serde_json::to_value(command)?;
        } else {
            ensure!(state == CaseState::Missing, "Lost system process {id}");
        }
        ensure!(
            observed.insert(id.into(), item).is_none(),
            "Repeated system observation"
        );
    }
    report["component_passed"] = report["passed"].clone();
    report["component_cases"] = Value::Object(observed);
    report["failed_cases"] = Value::Object(failures);
    Ok(())
}

/// The selected suite owns only the resources its live checks will consume.
enum PreparedSuite<'a> {
    Collection(Published),
    Lifecycle(Resolved<'a>),
    Delivery,
}

fn exercise(
    root: &Path,
    run: &RunContext,
    scratch: &Scratch,
    suite: Suite,
    manager: Option<Manager<'_>>,
) -> AnyhowResult<Value> {
    let (name, roles) = owner(suite)?;
    let work = scratch.capture(name)?;
    let inputs = ContextInputs::capture(root, run)?;
    let references = roles
        .map(|audience| References::open(root, audience))
        .transpose()?;
    let cases = cases::checked(suite)?;
    let prepared = match (suite, manager) {
        (Suite::Collection, None) => {
            let commit = inputs.source.identity["workspace_head"]
                .as_str()
                .context("No collection revision")?;
            PreparedSuite::Collection(Published::prepare(root, &work.join("sdk"), commit, run)?)
        }
        (Suite::Lifecycle, Some(owner)) => {
            PreparedSuite::Lifecycle(owner.resolve(&work.join("manager"), run)?)
        }
        (Suite::Delivery, None) => PreparedSuite::Delivery,
        _ => anyhow::bail!("Wrong service selection for {name}"),
    };
    let host = Native::build(
        root,
        &root.join("target"),
        &work.join("installed"),
        Some((&inputs.store, &inputs.ui_tree)),
        run,
    )?;
    host.verify()?;
    let probe = SchemaProbe::capture(
        run,
        &work.join("iec-probe"),
        &host.directory.join("ng-gateway-bin"),
        Target::host()?,
    )?;
    host.verify()?;
    let case_owner = run.bounded(CASE_TIMEOUT)?;
    let compiled = scratch.capture("compiled")?;
    let release = ReleaseSet::capture(
        root,
        &compiled,
        &root.join("target"),
        &case_owner,
        &inputs.source,
        Selection::Cases(suite, &cases, Some(&host)),
    )?;
    let dir = scratch.capture("cases")?;
    let mut report = cases::measure(suite, &dir, &release, &case_owner)?;
    inputs.identify(&mut report)?;
    report["compilation"] = read_json(&release.directory.join("cargo-terminal.json"))?;
    let receipt = release.directory.join("build-receipt.json");
    let original: Value = read_json(&receipt)?;
    ensure!(
        original == release.manifest && release.identity["receipt_sha256"] == digest(&receipt)?,
        "Replaced original system receipt"
    );
    report["compiler_receipt"] = original;
    components(&mut report, &dir)?;
    compilation(root, suite, &report, &inputs.source.identity)?;
    case_owner.check_active()?;
    let peer = Peer::build(root, &work, run)?;
    let job = SystemRun {
        root,
        work,
        inputs,
        host,
        peer,
        scope: run,
        release,
        references,
    };
    let verified = match prepared {
        PreparedSuite::Lifecycle(owner) => lifecycle::exercise(&job, owner)?,
        PreparedSuite::Collection(sdk) => acquisition::exercise(&job, &sdk)?,
        PreparedSuite::Delivery => delivery::exercise(&job)?,
    };
    job.host.verify()?;
    job.inputs.verify(root, run)?;
    job.peer.verified()?;
    if matches!(suite, Suite::Lifecycle | Suite::Collection) {
        report["verification_peer_sha256"] = json!(&job.peer.sha256);
    }
    if let Some(references) = &job.references {
        references.verify()?;
        report["references"] = references.report()?;
    }
    let after = Native::current(root, &job.inputs.ui_tree)?;
    ensure!(
        after.directory == job.host.directory && after.files == job.host.files,
        "Swapped installed selection"
    );
    report["build_id"] = json!(job.host.build_id);
    report["external"] = json!({"cohort":job.host.files,"native_manifest":job.host.proof,"iec_schema_probe":probe,"verified":verified});
    let remaining = super::evaluate(suite, &report, manager)?;
    ensure!(remaining.is_empty(), "Incomplete {name}: {remaining:?}");
    report["coverage"] = json!("complete");
    report["remaining"] = json!([]);
    report["schema_version"] = json!(super::SYSTEM_VERSION);
    report["state"] = json!(TerminalState::Passed);
    let fields = report.as_object_mut().context("Invalid system result")?;
    fields.remove("cases");
    fields.remove("inputs_sha256");
    run.check_active()?;
    Ok(report)
}

pub(in crate::verify) fn run(suite: Suite, manager: Option<Manager<'_>>) -> AnyhowResult<()> {
    let (name, _) = owner(suite)?;
    let root = workspace_root()?.canonicalize()?;
    let run = RunContext::install()?;
    let scratch = Scratch::new(&root.join("target"))?;
    let path = publication(&root, &format!("{name}-system"))?;
    let result = exercise(&root, &run, &scratch, suite, manager);
    let result = match (result, scratch.close()) {
        (Ok(value), Ok(())) => run.check_active().map(|()| value),
        (Err(a), Err(b)) => Err(a).context(format!("System cleanup: {b:#}")),
        (Err(e), _) | (_, Err(e)) => Err(e),
    };
    let report = match result {
        Ok(data) => data,
        Err(error) => {
            let (state, signal) = TerminalState::failure(&error);
            let reason = format!("{error:#}");
            let data = json!({"schema_version":super::SYSTEM_VERSION,"suite":name,"state":state,"coverage":"incomplete","remaining":[name],
                "external_signal":signal,"diagnostic":reason,"error":reason});
            return match receipts::terminal(&path, &data) {
                Ok(()) => Err(error),
                Err(secondary) => {
                    Err(error).context(format!("Cannot publish system failure: {secondary:#}"))
                }
            };
        }
    };
    receipts::terminal(&path, &report)?;
    let raw = read_json::<Value>(&path)?;
    ensure!(raw == report, "Replaced system result");
    let (observed, _) = Inputs::provenance(&root, &run)?;
    super::review(&root, suite, &raw, &observed, manager)?;
    run.check_active()
}
