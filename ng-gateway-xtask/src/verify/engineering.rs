//! The normal gates borrow one current Release and never accept an externally supplied build directory.
use super::{
    abi::digest,
    benchmarks,
    bindings::{self, Gate},
    cases, checkout,
    command::GateReceipt,
    compiled, coordinates,
    evidence::{read_json, regular_digest, valid_hash, ObservedInput, Original, Transcript},
    execution::{storage::Scratch, Interrupted, RunContext},
    gateway::driver,
    native_cases::Catalogue,
    profiles,
    qualification::{self, architecture::REVIEWS, Coverage, Scope},
    quality_checks::{self, QualitySelection},
    receipts,
    release::{
        capture::{ReleaseSet, Selection},
        inputs::{Inputs, Origin},
    },
    retired::Libraries,
    terminal::{self, TerminalState},
    Comparison, Performance,
};
use crate::architecture::{
    authored::{self, native_macro_test::capture as test_macros, Evidence, Inspection},
    semantic_capture::Capture,
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::{BufWriter, Error as IoError, Result as StdResult, Write},
    path::Path,
    time::Duration,
};

const FAILURE_DETAIL_CHARS: usize = 4096;

/// Diagnostics are retained only while the current run owns its files.
fn failure(error: &AnyhowError) -> Value {
    let mut status = json!({"state":"UNVERIFIED","detail":format!("{error:#}").chars().take(FAILURE_DETAIL_CHARS).collect::<String>()});
    if let Some(Interrupted(signal)) = error.downcast_ref::<Interrupted>() {
        status["state"] = json!("INTERRUPTED");
        status["external_signal"] = json!(signal);
    }
    status
}

fn captured<T>(result: AnyhowResult<T>, destination: &mut Value) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            *destination = failure(&error);
            None
        }
    }
}

struct ReportWriter {
    file: BufWriter<File>,
    remaining: u64,
    digest: Transcript,
}

impl Write for ReportWriter {
    fn write(&mut self, buf: &[u8]) -> StdResult<usize> {
        if buf.len() as u64 > self.remaining {
            return Err(IoError::other("Oversized architecture report"));
        }
        let n = self.file.write(buf)?;
        self.digest.write_all(&buf[..n])?;
        self.remaining -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> StdResult<()> {
        self.file.flush()
    }
}

struct Batch<'a> {
    root: &'a Path,
    run: &'a RunContext,
    base: &'a Path,
    inputs: &'a Inputs,
    release: &'a ReleaseSet,
    verifier: &'a str,
    // A single-use independent terminal. No source or mutable report survives the observation.
    audit: Option<AnyhowResult<String>>,
}

impl Batch<'_> {
    fn architecture(&mut self, gate: Gate, evidence: &Evidence<'_>) -> AnyhowResult<String> {
        if gate == Gate::Audit {
            return self.audit.take().context("No current strict observation")?;
        }
        ensure!(
            gate == Gate::Architecture && self.audit.is_none(),
            "Repeated architecture observation"
        );
        let (normal, strict) = authored::check(self.root, evidence, |observed| {
            let write = |role: Gate, inspection| -> AnyhowResult<String> {
                self.run.check_active()?;
                let directory = self.base.join(role.name());
                fs::create_dir(&directory)?;
                let path = directory.join("report.json");
                let mut writer = ReportWriter {
                    file: BufWriter::new(File::create_new(&path)?),
                    remaining: role.report_limit(),
                    digest: Transcript::default(),
                };
                let result = observed.assess(inspection, &mut writer);
                writer.flush()?;
                result?;
                Ok(writer.digest.finish())
            };
            (
                write(Gate::Architecture, Inspection::Architecture { json: true }),
                write(
                    Gate::Audit,
                    Inspection::FunctionAudit {
                        json: true,
                        require_reviewed: true,
                    },
                ),
            )
        })?;
        self.audit = Some(strict);
        normal
    }

    fn performance(&self, dir: &Path) -> AnyhowResult<Value> {
        let path = self
            .release
            .roots
            .intermediates
            .join("foundation-performance/gateway/current-summary.json");
        let initial = path
            .try_exists()?
            .then(|| regular_digest(&path, receipts::SUMMARY_LIMIT))
            .transpose()?;
        Performance::Gateway.run(Some(Comparison::Foundation))?;
        self.run.check_active()?;
        let (mut report, observed) = ObservedInput::json(&path, receipts::SUMMARY_LIMIT)?;
        ensure!(
            initial.as_ref() != Some(&observed.sha256)
                && report["checkout"] == checkout::current(self.root)?
                && report["toolchain"] == self.inputs.identity["toolchain"]
                && report["cargo_lock_sha256"] == self.inputs.hashes["Cargo.lock"]
                && report["source_sha256"] == self.inputs.identity["source_sha256"]
                && report["verifier_sha256"] == self.inputs.identity["verifier_sha256"],
            "Unbound or incomplete foundation comparison"
        );
        driver::inspect(self.root, Comparison::Foundation, &report)?;
        observed.recheck(&path)?;
        let claims = bindings::observations(Gate::Performance, |_| None)?;
        ensure!(
            claims.missing.is_empty(),
            "Missing performance observations"
        );
        report["source_items"] = serde_json::to_value(claims.items)?;
        report["scope"] = json!("paired_dynamic_host");
        receipts::terminal(&dir.join("report.json"), &report)?;
        Ok(report)
    }

    fn measure(&mut self, gate: Gate, evidence: &Evidence<'_>) -> AnyhowResult<(Value, Original)> {
        self.run.check_active()?;
        let directory = self.base.join(gate.name());
        self.inputs
            .recheck(self.root, self.run)
            .with_context(|| format!("Different inputs before {}", gate.name()))?;
        let path = directory.join("report.json");
        let (mut report, original) = match gate {
            Gate::Architecture | Gate::Audit => {
                let checked = self.architecture(gate, evidence);
                let original = ObservedInput::json(&path, gate.report_limit());
                let expected = checked.map_err(|error| match &original {
                    Ok((raw, _)) => error.context(format!(
                        "Architecture obligations: {}",
                        qualification::unresolved(raw)
                    )),
                    Err(_) => error,
                })?;
                let (report, observed) = original?;
                ensure!(
                    observed.sha256 == expected,
                    "Replaced {} observation",
                    gate.name()
                );
                (report, observed)
            }
            Gate::Config | Gate::Contracts | Gate::System | Gate::Schema | Gate::Performance => {
                fs::create_dir(&directory)?;
                let report = if gate == Gate::Performance {
                    self.performance(&directory)?
                } else {
                    let budget = self.run.bounded(Duration::from_secs(2400))?;
                    let report = cases::gate(gate, self.root, &directory, self.release, &budget)?;
                    receipts::terminal(&path, &report)?;
                    ensure!(
                        report["build"] == self.release.identity
                            && report["inputs_sha256"] == self.inputs.hashes
                            && report["missing_source_scenarios"] == json!([])
                            && report["remaining"] == json!([]),
                        "Gate {} has stale inputs or open obligations: {}",
                        gate.name(),
                        qualification::unresolved(&report)
                    );
                    report
                };
                let (raw, observed) = ObservedInput::json(&path, gate.report_limit())?;
                ensure!(
                    Coverage::deserialize(&report["coverage"])? == Coverage::Complete
                        && raw == report,
                    "Changed or incomplete {} report",
                    gate.name()
                );
                (report, observed)
            }
        };
        let claims = qualification::claims(gate, &report)?;
        let mut summary = json!({"command":gate.command(),"state":TerminalState::Passed,"exit_code":0,
            "owner":gate,"coverage":Coverage::Complete,"scope":report["scope"],"report_sha256":original.sha256,
            "source_sha256":self.inputs.identity["source_sha256"],"release_sha256":self.release.identity["receipt_sha256"],
            "verifier_sha256":self.verifier,"claims":claims});
        if coordinates::suite(gate).is_some() {
            summary["cases"] = coordinates::summarize(gate, &directory, &report)?;
        }
        match gate {
            Gate::Architecture | Gate::Audit => {
                let layout = &report["module_layout"];
                summary["measurement_layout"] = json!({
                    "receipt_sha256":layout["compiled_measurement_macros"]["scopes"][0]["receipt_sha256"],
                    "inference_sha256":layout["measurement_inference_sha256"],
                    "macro_sites":layout["measurement_macro_coverage"]["resolved"],
                });
                for (mode, key) in [
                    ("default", "source_bindings"),
                    ("tests", "test_source_bindings"),
                ] {
                    let proof = &mut report["module_layout"][key];
                    summary["source_bindings"][mode] = if gate == Gate::Architecture {
                        proof.take()
                    } else {
                        proof["receipt_sha256"].take()
                    };
                }
                for (family, rule) in REVIEWS {
                    let mut observation = report["family_reports"][family]["rules"][rule].take();
                    // All three entries and their independent qualification were verified by claims.
                    observation["cases_qualified"] = json!(true);
                    summary["rule_reviews"][rule] = observation;
                }
            }
            Gate::System => {
                for field in [
                    "native_abi_layout",
                    "retired_paths",
                    "inv11_selected_path_witnesses",
                ] {
                    summary[field] = report[field].take();
                }
            }
            Gate::Performance => {
                summary["host_measurements"] = report["host_measurements"].take();
            }
            Gate::Config => {
                for field in ["tests", "compose", "helm", "tools"] {
                    summary["deployments"][field] = report[field].take();
                }
            }
            Gate::Contracts => summary["schema_codegen"] = report["schema_codegen"].take(),
            Gate::Schema => {}
        }
        self.release.verify(&BTreeMap::new())?;
        original.recheck(&path)?;
        self.inputs
            .recheck(self.root, self.run)
            .with_context(|| format!("Changed inputs during {}", gate.name()))?;
        receipts::terminal(&directory.join("gate.json"), &summary)?;
        Ok((summary, original))
    }
}

/// Read Cargo's command even when a later action failed to finish the Release.
/// Only the original bounded output and its matching offset may explain a failure.
struct WorkspaceCommand {
    state: TerminalState,
    producer: Value,
    tests: Option<Value>,
}

impl WorkspaceCommand {
    fn read(dir: &Path, source: &Value) -> AnyhowResult<Self> {
        ensure!(valid_hash(source), "Missing workspace source identity");
        let (producer, terminal) =
            ObservedInput::json(&dir.join("cargo-terminal.json"), receipts::SUMMARY_LIMIT)?;
        let state = TerminalState::read_command(&producer)
            .context("Validate the Release process and declared terminal state")?;
        let tests = (state != TerminalState::Passed).then(|| {
            Self::failed_tests(dir, source, &producer, &terminal.sha256)
                .unwrap_or_else(|error| failure(&error))
        });
        Ok(Self {
            state,
            producer,
            tests,
        })
    }

    fn failed_tests(
        dir: &Path,
        source: &Value,
        producer: &Value,
        terminal: &str,
    ) -> AnyhowResult<Value> {
        let original: Value = read_json(&dir.join("workspace-tests.json"))?;
        let offset = original["test_stdout_start_bytes"]
            .as_u64()
            .context("Missing workspace output boundary")?;
        ensure!(
            original["cargo_terminal_sha256"] == terminal
                && original["source_sha256"] == *source
                && original["command_exit_code"] == producer["exit_code"]
                && original["command_state"] == producer["state"]
                && original["build_finished_success"] == true,
            "Failed test output is from a different command"
        );
        let log = dir.join("cargo-test.stdout");
        ensure!(
            producer["log"]["sha256"] == digest(&log)?
                && producer["log"]["bytes"] == log.metadata()?.len(),
            "Changed failed test output"
        );
        Ok(terminal::read_tests(&log, offset)?.0)
    }
}

/// Preserve a failed workspace's primary diagnosis independently from a later
/// assembly error. A passed compiler command never certifies a missing build.
pub(super) fn assembly_failure(
    dir: &Path,
    source: &Value,
    error: AnyhowError,
    report: &mut Value,
) -> AnyhowError {
    let mut unavailable = failure(&error);
    unavailable["source_sha256"] = source.clone();
    unavailable["cargo_events_sha256"] = Value::Null;
    let mut primary = error;
    if dir.join("cargo-terminal.json").is_file() {
        match WorkspaceCommand::read(dir, source) {
            Ok(command) => {
                unavailable["exit_code"] = command.producer["exit_code"].clone();
                unavailable["producer"] = command.producer;
                if let Some(tests) = command.tests {
                    let cases = tests["failed_cases"]
                        .as_array()
                        .and_then(|names| names.first())
                        .and_then(Value::as_str);
                    let detail = match cases {
                        Some(name) => format!(
                            "Release tests {} (including {})",
                            command.state,
                            name.chars().take(FAILURE_DETAIL_CHARS).collect::<String>()
                        ),
                        None => format!("Release command {}", command.state),
                    };
                    unavailable["assembly_failure"] = failure(&primary);
                    unavailable["tests"] = tests;
                    unavailable["state"] = json!(command.state);
                    unavailable["detail"] = json!(detail);
                    primary = primary.context(detail);
                }
            }
            Err(read) => unavailable["command_readback"] = failure(&read),
        }
    }
    *report = unavailable;
    primary
}

/// A compiled workspace with failed tests is still useful for independent diagnostics.
/// Keep the unsuccessful command and only parse the passed-suite inventory on success.
pub(super) fn workspace_result(
    dir: &Path,
    identity: &Value,
    ui_tree: &Value,
    audit: &Value,
) -> AnyhowResult<(TerminalState, Value)> {
    let command = WorkspaceCommand::read(dir, &identity["source_sha256"])?;
    let mut record = json!({"exit_code":command.producer["exit_code"],"state":command.state,
        "source_sha256":identity["source_sha256"],"cargo_events_sha256":identity["cargo_events_sha256"],
        "receipt_sha256":identity["receipt_sha256"],"ui_tree":ui_tree,"compiler_audit":audit});
    if let Some(tests) = command.tests {
        record["tests"] = tests;
        record["producer"] = command.producer;
    }
    Ok((command.state, record))
}

fn record(
    base: &Path,
    root: &Path,
    run: &RunContext,
    target: &Path,
    inputs: &Inputs,
    scope: Scope,
    report: &mut Value,
) -> AnyhowResult<()> {
    let tool = env::current_exe()?.canonicalize()?;
    let verifier = inputs.identity["verifier_sha256"]
        .as_str()
        .context("Missing selected verifier")?;
    run.check_active()?;
    let dir = base.join("release");
    fs::create_dir(&dir)?;
    let prepared = QualitySelection::prepare(root, inputs).and_then(|selected| {
        let selection = match inputs.origin {
            Origin::Registered => Selection::Workspace,
            Origin::Worktree { .. } => {
                ensure!(
                    scope == Scope::Engineering,
                    "Invalid scope for editable inputs"
                );
                Selection::WorktreeEngineering
            }
        };
        let release = ReleaseSet::capture(root, &dir, target, run, inputs, selection)?;
        Ok((selected, release))
    });
    let (selected, release) = match prepared {
        Ok(value) => value,
        Err(error) => {
            return Err(assembly_failure(
                &dir,
                &inputs.identity["source_sha256"],
                error,
                &mut report["release"],
            ))
        }
    };
    let (state, workspace) = workspace_result(
        &dir,
        &release.identity,
        &inputs.external["ui_tree"],
        &release.manifest["compiler_audit"],
    )?;
    report["release"] = workspace;
    if matches!(inputs.origin, Origin::Worktree { .. }) {
        report["release"]["worktree_only"] = release.manifest["worktree_only"].clone();
    }
    if scope != Scope::Architecture {
        report["benchmark_profiles"] = benchmarks::capture(
            root,
            target,
            &base.join("benchmarks"),
            inputs.identity["toolchain"]
                .as_str()
                .context("Missing compiler identity")?,
            run,
        )
        .unwrap_or_else(|err| failure(&err));
    }
    run.check_active()?;
    if state == TerminalState::Passed {
        let mut build = compiled::capture(root, &release, run)?;
        report["release"]["tests"] = build["totals"].take();
        report["release"]["compiled"] = build["build"].take();
        if scope.gates().contains(&Gate::System) {
            report["release"]["compiled"]["consumer_libraries"] =
                serde_json::to_value(Libraries::capture(root, &release)?)?;
        }
    }
    let native = base.join("native");
    fs::create_dir(&native)?;
    let catalogue = captured(
        Catalogue::capture(root, &release, &native, run),
        &mut report["native_tests"],
    )
    .map(|catalogue| {
        report["native_tests"] = catalogue.summary;
        catalogue.path
    });
    run.check_active()?;
    let mut semantic = captured(
        Capture::collect(root, run, &release, base),
        &mut report["semantic_scopes"],
    );
    if let Some(proof) = &mut semantic {
        report["semantic_scopes"] = proof.summary.take();
        report["release"]["units"] = proof.products.take();
    }
    let mut macro_path = None;
    if let (Some(catalogue), Some(capture)) = (&catalogue, &semantic) {
        let folder = base.join("native-macros");
        fs::create_dir(&folder)?;
        match test_macros::collect(root, &release, run, capture, catalogue, &folder) {
            Ok((path, summary)) => {
                macro_path = Some(path);
                report["native_tests"]["test_macros"] = summary;
            }
            Err(error) => report["native_tests"]["test_macros"] = failure(&error),
        }
    }
    run.check_active()?;
    let profile_dir = base.join("legal-cargo");
    let profile_proof = profiles::capture(root, &profile_dir, &release, run);
    let profiles = profile_proof.is_ok().then_some(profile_dir.as_path());
    report["cargo_profiles"] = profile_proof.unwrap_or_else(|err| failure(&err));
    report["quality_checks"] =
        quality_checks::capture(root, &base.join("quality-checks"), target, selected, run)
            .unwrap_or_else(|err| failure(&err));
    run.check_active()?;
    let mut evidence = Evidence {
        semantic: semantic.as_ref(),
        release: Some(&release),
        profiles,
        macros: macro_path.as_deref(),
        catalogue: catalogue.as_deref(),
        contracts: None,
    };
    let mut batch = Batch {
        root,
        run,
        base,
        inputs,
        release: &release,
        verifier,
        audit: None,
    };
    let contracts = base.join(Gate::Contracts.name());
    let mut originals = BTreeMap::new();
    report["commands"] = qualification::collect(scope, |gate| {
        let status = batch.measure(gate, &evidence).and_then(|(row, original)| {
            let receipt = GateReceipt::capture(base, gate, &row, &original)?;
            ensure!(
                originals.insert(gate.name(), receipt).is_none(),
                "Duplicate original gate"
            );
            Ok(row)
        });
        if gate == Gate::Contracts && status.is_ok() {
            evidence.contracts = Some(&contracts);
        }
        match &status {
            Ok(_) => println!("Verified {}", gate.command()),
            Err(error) => eprintln!(
                "{} failed: {}",
                gate.command(),
                format!("{error:#}").chars().take(1024).collect::<String>()
            ),
        }
        status
    })?;
    run.check_active()?;
    report["gate_originals"] = serde_json::to_value(originals)?;
    ensure!(verifier == digest(&tool)?, "Changed verifier program");
    if let Err(error) = inputs.recheck(root, run) {
        report["input_changes"] = json!(["workspace, method or external inputs"]);
        return Err(error).context("Qualification inputs changed");
    }
    Ok(())
}

/// A working receipt never replaces the registered engineering result.
pub(super) fn worktree() -> AnyhowResult<()> {
    let root = crate::workspace_root()?.canonicalize()?;
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), Into::into);
    let path = target.join("engineering-worktree/current-results.json");
    capture(&root, &target, Scope::Engineering, &path, true)?;
    println!(
        "Local engineering verified: six gates, qualification=false, {}",
        path.display()
    );
    Ok(())
}

/// Publish failure and success through the same atomic path, after all owned scratch is gone.
pub(super) fn capture(
    root: &Path,
    target: &Path,
    scope: Scope,
    path: &Path,
    local: bool,
) -> AnyhowResult<()> {
    let run = RunContext::install()?;
    let scratch = Scratch::new(target)?;
    let base = scratch.capture("qualification")?;
    fs::create_dir_all(path.parent().context("Missing summary directory")?)?;
    receipts::check_destination(path)?;
    let inputs = if local {
        ensure!(
            scope == Scope::Engineering
                && path == target.join("engineering-worktree/current-results.json"),
            "Worktree result cannot occupy a registered slot"
        );
        Inputs::worktree(root, &run)
    } else {
        Inputs::capture(root, &run)
    }
    .context("Capture qualification inputs");
    let mut report = inputs
        .as_ref()
        .map_or_else(|_| json!({}), |inputs| inputs.identity.clone());
    report["schema_version"] = json!(scope.version());
    report["suite"] = json!(scope);
    if local {
        report["qualification"] = json!(false);
        if let Ok(Inputs {
            origin: Origin::Worktree { removed },
            ..
        }) = &inputs
        {
            report["worktree_only"] = json!({"deleted":removed});
        }
    }
    report["at_utc"] = json!(Utc::now().to_rfc3339());
    report["commands"] = json!(scope
        .gates()
        .iter()
        .map(|gate| json!({"command":gate.command(),
        "state":"NOT_RUN","coverage":"incomplete","exit_code":null}))
        .collect::<Vec<_>>());
    let result = inputs.and_then(|inputs| {
        record(&base, root, &run, target, &inputs, scope, &mut report)?;
        Ok(inputs)
    });
    if let Err(error) = &result {
        report["failure"] = failure(error);
    }
    let cleanup = scratch.close();
    if let Err(error) = &cleanup {
        report["cleanup_error"] = json!(format!("{error:#}"));
    }
    let interruption = run.check_active();
    if let Err(error) = &interruption {
        report["interruption"] = failure(error);
    }
    let publication = (|| -> AnyhowResult<()> {
        receipts::terminal(path, &report)?;
        let (raw, published) = ObservedInput::json(path, receipts::SUMMARY_LIMIT)?;
        ensure!(raw == report, "Published summary changed");
        if let (Ok(selected), Ok(()), Ok(())) = (&result, &cleanup, &interruption) {
            match selected.origin {
                Origin::Registered => qualification::verify(root, &raw, &selected.identity, scope)?,
                Origin::Worktree { .. } => qualification::verify_worktree(root, &raw, selected)?,
            }
            published.recheck(path)?;
        }
        Ok(())
    })();
    let mut primary = interruption.and(result.map(drop));
    for result in [cleanup, publication] {
        if let Err(error) = result {
            primary = match primary {
                Ok(()) => Err(error),
                Err(first) => Err(first).context(format!(
                    "Additional retirement or publication failure: {error:#}"
                )),
            };
        }
    }
    primary?;
    run.check_active()
}
