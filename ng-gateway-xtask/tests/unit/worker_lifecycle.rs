//! Use this test executable as a controlled worker. No shell or interpreter participates.
use super::{CommandSpec, Output, ProcessOutcome, RunContext, ServiceExit};
use crate::verify::{
    cases,
    evidence::decode,
    performance::runner,
    terminal::{self, EnvironmentStop, ExitPolicy, ProcessFacts, TerminalState},
};
use anyhow::{bail, ensure, Context, Result as AnyhowResult};
use rustix::process::{kill_process, Pid, Signal};
use serde::Deserialize;
use serde_json::{json, Value};
use signal_hook::{consts::SIGTERM, flag};
use std::{
    env,
    fs::{self, File, Permissions},
    io::{self, Error as IoError, Read, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{self, Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const ENTRY: &str =
    "verify::execution::tests::specific_failure_survives_unavailable_disk_telemetry";
const ROLE: &str = "NG_TEST_WORKER_LIFECYCLE";
const ARGS: [&str; 3] = ["--exact", ENTRY, "--nocapture"];

/// R048. A wall-clock rollback cannot move a completed process into the next window.
#[test]
fn real_process_intervals_survive_backward_wall_time() -> AnyhowResult<()> {
    let storage = tempfile::tempdir()?;
    let root = storage.path().canonicalize()?;
    let run = RunContext::install()?;
    let mut end = None;
    let mut legacy = None;
    for (ordinal, at) in ["2026-12-04T12:00:00+00:00", "2026-12-04T11:59:59+00:00"]
        .iter()
        .enumerate()
    {
        let response =
            worker(&root, "ok")?.run(&run, &root.join(format!("case-{ordinal}")), &[])?;
        assert_eq!(response.state, TerminalState::Passed);
        let mut record = serde_json::to_value(&response)?;
        record["at_utc"] = json!(at);
        end = Some(terminal::MeasurementEnd::read(&record, end)?);
        assert_eq!(
            end,
            Some(terminal::MeasurementEnd::Monotonic(
                response.monotonic_ns.end
            ))
        );
        record
            .as_object_mut()
            .context("Invalid terminal")?
            .remove("monotonic_ns");
        let wall = terminal::MeasurementEnd::read(&record, legacy);
        if ordinal == 0 {
            legacy = Some(wall?);
        } else {
            assert!(wall.unwrap_err().to_string().contains("runs overlap"));
        }
    }
    Ok(())
}

/// Restrict a test role to the current executable in a private working directory.
fn worker(root: &Path, role: &str) -> AnyhowResult<CommandSpec> {
    let mut spec = CommandSpec::new(&env::current_exe()?, root, Duration::from_secs(5))?;
    spec.command().args(ARGS).env(ROLE, role);
    spec.poll = Duration::from_millis(10);
    spec.term_grace = Duration::from_millis(250);
    spec.kill_grace = Duration::from_secs(1);
    Ok(spec)
}

/// A sibling process must never be targeted by a different command's cleanup.
fn launch(root: &Path, role: &str) -> AnyhowResult<Child> {
    Ok(Command::new(env::current_exe()?)
        .current_dir(root)
        .args(ARGS)
        .env_clear()
        .env(ROLE, role)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?)
}

/// Use the file witness to establish ownership before signalling the controller.
fn await_ready(path: &Path) -> AnyhowResult<()> {
    let start = Instant::now();
    while !path.try_exists()? {
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "Readiness deadline: {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// Each intentionally abandoned test process has its own independent upper bound.
fn child_role(role: &str) -> AnyhowResult<()> {
    let here = env::current_dir()?;
    match role {
        "controller" => {
            let run = RunContext::install()?;
            let result = worker(&here, "blocking")?.run(&run, &here.join("worker"), &[])?;
            let prevented =
                worker(&here, "must-not-launch")?.run(&run, &here.join("prevented"), &[])?;
            fs::write(
                "observed.tmp",
                serde_json::to_vec(&json!([result, prevented]))?,
            )?;
            fs::rename("observed.tmp", "observed.json")?;
        }
        "caller" => {
            let mut controller = launch(&here, "controller")?;
            await_ready(Path::new("ready"))?;
            ensure!(
                controller.try_wait()?.is_none(),
                "Controller unexpectedly ended"
            );
            process::exit(7);
        }
        "must-not-launch" => {
            File::create_new("admitted")?;
        }
        "abort" | "exit-six" => {
            fs::write("ready", process::id().to_string())?;
            await_ready(Path::new("fire"))?;
            if role == "abort" {
                process::abort();
            }
            process::exit(6);
        }
        "blocking" | "ignore-term" | "unrelated" | "service" => {
            let hit = Arc::new(AtomicBool::new(false));
            if matches!(role, "ignore-term" | "service") {
                flag::register(SIGTERM, Arc::clone(&hit))?;
            }
            let file = File::create_new("owner")?;
            file.try_lock()?;
            println!("native compiler running");
            eprintln!("compiler diagnostic");
            fs::write("ready.tmp", process::id().to_string())?;
            fs::rename("ready.tmp", "ready")?;
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(8) && !Path::new("finish").exists() {
                if hit.swap(false, Ordering::AcqRel) {
                    fs::write("received", "TERM")?;
                    if role == "service" {
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        "duplex" => {
            let block = [b'x'; 8192];
            for _ in 0..48 {
                io::stderr().write_all(&block)?;
                io::stdout().write_all(&block)?;
            }
            let mut data = Vec::new();
            io::stdin().take(512 * 1024 + 1).read_to_end(&mut data)?;
            ensure!(data == vec![b'i'; 512 * 1024], "Unexpected command input");
            println!("input consumed");
        }
        "flood" => {
            for _ in 0..256 {
                io::stdout().write_all(&[b'x'; 8192])?;
            }
        }
        "ok" => {
            println!("physical fixture finished");
        }
        "failure" => {
            eprintln!("configured fixture failed");
            process::exit(7);
        }
        "diagnostic" => {
            eprintln!("an input named ENVIRONMENT_DECLARED_OPERATION_TIMEOUT was rejected");
            process::exit(7);
        }
        "space" | "quota" => {
            let number = if role == "space" {
                libc::ENOSPC
            } else {
                libc::EDQUOT
            };
            eprintln!("{}", IoError::from_raw_os_error(number));
            process::exit(1);
        }
        other => bail!("Unrecognized fixture: {other}"),
    }
    Ok(())
}

/// A diagnostic token must not turn an ordinary child failure into an environment stop.
#[test]
fn deadline_classification_uses_the_observed_cause() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let run = RunContext::install()?;
    let failure = worker(&root, "diagnostic")?.run(&run, &root.join("failed"), &[])?;
    assert_eq!(failure.facts.exit_code, Some(7));
    let ordinary = failure.require_success().expect_err("Exit seven");
    assert!(format!("{ordinary:#}").contains("ENVIRONMENT_DECLARED_OPERATION_TIMEOUT"));
    let mut slow = worker(&root, "blocking")?;
    slow.timeout = Duration::from_millis(200);
    let timed = slow.run(&run, &root.join("slow"), &[])?;
    assert_eq!(timed.state, TerminalState::EnvironmentStop);
    let stopped = timed.require_success().expect_err("Worker deadline");
    let expired = run
        .bounded(Duration::ZERO)?
        .check_active()
        .expect_err("Admission deadline");
    for (cause, state) in [
        (ordinary, "FAILED"),
        (stopped.context("retiring a worker"), "ENVIRONMENT_STOP"),
        (expired.context("preparing inputs"), "ENVIRONMENT_STOP"),
    ] {
        let path = root.join("current-results.json");
        runner::failure(&path, "collection", "components", &cause)?;
        let report: Value = decode(fs::read(&path)?.as_slice())?;
        assert_eq!(report["state"], state, "{cause:#}");
        assert_eq!(report["error"], format!("{cause:#}"));
    }
    temp.close()?;
    Ok(())
}

/// A zero exit cannot stand in for a service alive until the consumer finishes.
#[test]
fn service_exit_before_its_consumer_is_always_a_failure() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let run = RunContext::install()?;
    let early = worker(&root, "ok")?
        .with_service(
            &run,
            &root.join("early"),
            &[],
            ServiceExit::Success,
            |client, _| {
                let started = Instant::now();
                while started.elapsed() < Duration::from_secs(2) {
                    client.check_active()?;
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(())
            },
        )
        .unwrap_err();
    assert!(
        format!("{early:#}").contains("Service exited before its consumer"),
        "{early:#}"
    );
    run.check_active()?;
    Ok(())
}

/// A failed caller releases its original service without masking the caller's error.
#[test]
fn service_is_waited_on_success_and_client_error() -> AnyhowResult<()> {
    let run = RunContext::install()?;
    for success in [true, false] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let attempt = worker(&root, "service")?.with_service(
            &run,
            &root.join("lease"),
            &[],
            ServiceExit::Success,
            |client, pid| {
                let ready = root.join("ready");
                await_ready(&ready)?;
                assert_eq!(fs::read_to_string(ready)?, pid.to_string());
                client.check_active()?;
                ensure!(success, "Rejected client request");
                Ok(pid)
            },
        );
        if success {
            let (_, report) = attempt?;
            assert!(
                report.facts.term_sent
                    && !report.facts.kill_sent
                    && report.facts.exit_code == Some(0)
            );
            let mut replay = serde_json::to_value(&report)?;
            replay["role"] = json!("service");
            assert_eq!(
                ProcessFacts::deserialize(&replay)?.verdict(ExitPolicy::Command)?,
                TerminalState::RunnerError
            );
            assert!(TerminalState::read_command(&replay).is_err());
            assert_eq!(
                report.facts.verdict(ExitPolicy::Service)?,
                TerminalState::Passed
            );
        } else {
            assert_eq!(attempt.unwrap_err().to_string(), "Rejected client request");
        }
        assert_eq!(fs::read_to_string(root.join("received"))?, "TERM");
        File::open(root.join("owner"))?.try_lock()?;
        run.check_active()?;
    }
    Ok(())
}

/// Material owners may only release keys after a consumer finishes, including its error path.
#[test]
fn retirement_file_is_sent_after_consumer_and_before_wait() -> AnyhowResult<()> {
    let run = RunContext::install()?;
    for success in [true, false] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let file = root.join("finish");
        let result = worker(&root, "blocking")?.with_service(
            &run,
            &root.join("material"),
            &[],
            ServiceExit::RetirementFile(&file, Duration::from_secs(1)),
            |ctx, _| {
                await_ready(&root.join("ready"))?;
                ctx.check_active()?;
                ensure!(!file.try_exists()?, "Premature retirement signal");
                ensure!(success, "Consumer failed");
                Ok(())
            },
        );
        if success {
            let (_, report) = result?;
            assert_eq!(report.facts.exit_code, Some(0));
            assert!(!report.facts.term_sent && !report.facts.kill_sent);
        } else {
            assert_eq!(result.unwrap_err().to_string(), "Consumer failed");
        }
        assert!(file.is_file());
        File::open(root.join("owner"))?.try_lock()?;
        assert!(worker(&root, "must-not-launch")?
            .with_service(
                &run,
                &root.join("another"),
                &[],
                ServiceExit::RetirementFile(&file, Duration::from_secs(1)),
                |_, _| Ok(())
            )
            .is_err());
        assert!(!root.join("admitted").exists());
        temp.close()?;
    }
    Ok(())
}

/// R052-R054. Real child exit and diagnostics take precedence over optional telemetry.
#[test]
fn specific_failure_survives_unavailable_disk_telemetry() -> AnyhowResult<()> {
    if let Ok(role) = env::var(ROLE) {
        return child_role(&role);
    }
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let run = RunContext::install()?;
    for (role, expected, detail) in [
        ("failure", 7, "configured fixture failed".to_owned()),
        ("space", 1, format!("os error {}", libc::ENOSPC)),
        ("quota", 1, format!("os error {}", libc::EDQUOT)),
    ] {
        let result = worker(&root, role)?.observe(&run, &root.join(role), &[], |_| Some(0))?;
        assert_eq!(
            (result.state, result.facts.exit_code),
            (TerminalState::Failed, Some(expected))
        );
        assert!(result.facts.environment_stop.is_none());
        let diagnostic = fs::read_to_string(result.stderr.context("Missing diagnostic")?.path)?;
        assert!(diagnostic.contains(&detail), "{diagnostic}");
    }
    for (name, lowest) in [("zero", Some(0)), ("unavailable", None)] {
        let mut first = true;
        let result = worker(&root, "ok")?.observe(&run, &root.join(name), &[], |_| {
            if first && lowest.is_some() {
                first = false;
                Some(1_000_000)
            } else {
                lowest
            }
        })?;
        assert_eq!(
            (result.state, result.facts.exit_code),
            (TerminalState::Passed, Some(0))
        );
        assert_eq!(result.minimum_free_bytes, lowest);
        assert!(
            fs::read_to_string(result.log.context("Missing stdout")?.path)?
                .contains("physical fixture finished")
        );
    }
    dir.close()?;
    Ok(())
}

/// A nested compiler operation may consume the remaining group budget but never reset it.
#[test]
fn nested_fixture_deadlines_retire_workers_and_prevent_readmission() -> AnyhowResult<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let run = RunContext::install()?;
    let batch = run.bounded(Duration::from_millis(500))?;
    let child = batch.bounded(Duration::from_secs(45))?;
    let stopped = worker(&root, "blocking")?.run(&child, &root.join("fixture"), &[])?;
    assert_eq!(
        stopped.facts.environment_stop,
        Some(EnvironmentStop::Deadline)
    );
    assert_eq!(stopped.facts.termination_signal, Some(libc::SIGTERM));
    File::open(root.join("owner"))?.try_lock()?;
    assert!(batch.check_active().is_err());
    let denied = worker(&root, "must-not-launch")?.run(&batch, &root.join("after"), &[])?;
    assert_eq!(
        denied.facts.environment_stop,
        stopped.facts.environment_stop
    );
    assert!(!root.join("admitted").exists());
    run.check_active()?;
    directory.close()?;
    Ok(())
}

/// R054-R055. A silent child may require KILL, without losing either diagnostic.
#[test]
fn timeout_escalation_is_group_local_and_keeps_both_logs() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let other = root.join("other");
    fs::create_dir(&other)?;
    let mut sibling = launch(&other, "unrelated")?;
    await_ready(&other.join("ready"))?;
    let run = RunContext::install()?;
    for (role, signal) in [("blocking", libc::SIGTERM), ("ignore-term", libc::SIGKILL)] {
        let cwd = root.join(role);
        fs::create_dir(&cwd)?;
        let mut spec = worker(&cwd, role)?;
        spec.timeout = Duration::from_millis(500);
        let outcome = spec.run(&run, &cwd.join("cargo-artifacts"), &[])?;
        assert_eq!(outcome.state, TerminalState::EnvironmentStop, "{outcome:?}");
        assert_eq!(
            serde_json::to_value(&outcome)?["environment_stop"],
            "ENVIRONMENT_DECLARED_OPERATION_TIMEOUT"
        );
        assert_eq!(outcome.facts.exit_code, Some(-signal));
        assert_eq!(outcome.facts.termination_signal, Some(signal));
        assert!(outcome.facts.term_sent && outcome.facts.cleanup_error.is_none());
        assert_eq!(outcome.facts.kill_sent, signal == libc::SIGKILL);
        if outcome.facts.kill_sent {
            assert_eq!(fs::read_to_string(cwd.join("received"))?, "TERM");
        }
        assert!(fs::read_to_string(cwd.join("cargo-artifacts.stdout"))?
            .contains("native compiler running"));
        assert!(
            fs::read_to_string(cwd.join("cargo-artifacts.stderr"))?.contains("compiler diagnostic")
        );
        let error = outcome
            .require_success()
            .expect_err("The timed-out compiler must not succeed");
        let message = format!("{error:#}");
        assert!(
            message.contains("native compiler running") && message.contains("compiler diagnostic"),
            "{message}"
        );
        File::open(cwd.join("owner"))?.try_lock()?;
        assert!(sibling.try_wait()?.is_none());
        assert!(File::open(other.join("owner"))?.try_lock().is_err());
    }
    File::create_new(other.join("finish"))?;
    assert!(sibling.wait()?.success());
    dir.close()?;
    Ok(())
}

/// The child fills both pipes before reading stdin. Sequential writes would deadlock.
#[test]
fn duplex_input_output_and_overflow_are_bounded() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let run = RunContext::install()?;
    let result =
        worker(&root, "duplex")?.run(&run, &root.join("balanced"), &vec![b'i'; 512 * 1024])?;
    assert_eq!(result.state, TerminalState::Passed, "{result:?}");
    assert_eq!(result.stderr.context("Missing stderr")?.bytes, 48 * 8192);
    assert!(
        fs::read_to_string(result.log.context("Missing output")?.path)?.contains("input consumed")
    );
    let mut protected = worker(&root, "duplex")?;
    protected.private_output()?;
    let result = protected.run(&run, &root.join("credentialed"), &vec![b'i'; 512 * 1024])?;
    assert_eq!(result.state, TerminalState::Passed);
    assert!(result.log.is_none() && result.stderr.is_none());
    for output in ["credentialed.stdout", "credentialed.stderr"] {
        assert!(!root.join(output).try_exists()?);
    }
    let mut flood = worker(&root, "flood")?;
    assert!(flood.limit_output(super::LOG_BYTES + 1).is_err());
    flood.limit_output(8192)?;
    assert!(flood.limit_output(8193).is_err());
    assert_eq!(
        Output::KafkaTopic.limits()?,
        (512 * 1024 * 1024, super::LOG_BYTES)
    );
    let result = flood.run(&run, &root.join("flood"), &[])?;
    assert_eq!(result.state, TerminalState::RunnerError, "{result:?}");
    assert!(result
        .facts
        .runner_error
        .as_deref()
        .is_some_and(|reason| reason.contains("exceeded")));
    assert_eq!(result.log.context("Missing bounded prefix")?.bytes, 8192);
    dir.close()?;
    Ok(())
}

/// An OS-level execution refusal never becomes a normal exit or a fabricated code.
#[test]
fn permission_failure_has_no_child_exit() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let tool = root.join("denied");
    fs::write(&tool, b"denied")?;
    fs::set_permissions(&tool, Permissions::from_mode(0o600))?;
    let result = CommandSpec::new(&tool, &root, Duration::from_secs(1))?.run(
        &RunContext::install()?,
        &root.join("attempt"),
        &[],
    )?;
    assert_eq!(
        (result.state, result.facts.exit_code),
        (TerminalState::RunnerError, None)
    );
    assert!(result
        .facts
        .runner_error
        .context("No spawn failure")?
        .contains(&format!("os error {}", libc::EACCES)));
    dir.close()?;
    Ok(())
}

/// Distinguish an external signal from a child killed during cleanup and from caller loss.
#[test]
fn interruption_stops_admission_even_when_the_caller_disappears() -> AnyhowResult<()> {
    for signal in [Some(Signal::INT), Some(Signal::TERM), None] {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let mut child = launch(
            &root,
            if signal.is_some() {
                "controller"
            } else {
                "caller"
            },
        )?;
        await_ready(&root.join("ready"))?;
        if let Some(signal) = signal {
            kill_process(Pid::from_child(&child), signal)?;
        }
        let status = child.wait()?;
        assert_eq!(status.code(), Some(if signal.is_some() { 0 } else { 7 }));
        await_ready(&root.join("observed.json"))?;
        let results: Vec<Value> = serde_json::from_slice(&fs::read(root.join("observed.json"))?)?;
        assert_eq!(results.len(), 2);
        for row in &results {
            TerminalState::read_command(row)?;
            assert!(row["cleanup_error"].is_null(), "{row}");
            if let Some(signal) = signal {
                assert_eq!(row["external_signal"], signal.as_raw());
                assert_eq!(row["state"], "INTERRUPTED");
            } else {
                assert_eq!(row["state"], "RUNNER_ERROR");
                assert_eq!(row["runner_error"], "Command coordinator exited");
            }
        }
        assert_eq!(results[0]["exit_code"], -libc::SIGTERM);
        assert!(results[1]["exit_code"].is_null());
        assert!(!root.join("admitted").exists());
        File::open(root.join("owner"))?.try_lock()?;
        dir.close()?;
    }
    Ok(())
}

/// Only a consumer that read the live journal may arm the dedicated fault executable.
#[test]
fn real_abort_is_distinct_from_a_normal_exit_and_unconfirmed_readiness() -> AnyhowResult<()> {
    let run = RunContext::install()?;
    for (role, observed) in [("abort", false), ("exit-six", true), ("abort", true)] {
        let owner = tempfile::tempdir()?;
        let root = owner.path().canonicalize()?;
        let trigger = root.join("fire");
        let result = worker(&root, role)?.with_service(
            &run,
            &root.join("fault"),
            &[],
            ServiceExit::Abort(&trigger, Duration::from_secs(4)),
            |ctx, _| {
                await_ready(&root.join("ready"))?;
                ctx.check_active()?;
                ensure!(!trigger.try_exists()?, "Trigger created before readiness");
                ensure!(observed, "No confirmed database observation");
                Ok(())
            },
        );
        assert_eq!(trigger.try_exists()?, observed);
        if role == "abort" && observed {
            let (_, report) = result?;
            assert_eq!(report.facts.exit_code, Some(-libc::SIGABRT));
            assert_eq!(report.facts.termination_signal, Some(libc::SIGABRT));
            assert!(!report.facts.kill_sent && !report.facts.term_sent);
            assert_eq!(report.state, TerminalState::Failed);
        } else {
            let reason = result.expect_err("An ordinary or unarmed exit must not prove a fault");
            let detail = format!("{reason:#}");
            assert!(
                detail.contains(if observed {
                    "abort"
                } else {
                    "No confirmed database observation"
                }),
                "{detail}"
            );
        }
        owner.close()?;
    }
    Ok(())
}

/// A planned installation interruption must remain a failed process in every replay.
#[test]
fn only_confirmed_submissions_may_receive_the_injected_kill() -> AnyhowResult<()> {
    let run = RunContext::install()?;
    for confirmed in [false, true] {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let result = worker(&dir, "service")?.with_service(
            &run,
            &dir.join("submission"),
            &[],
            ServiceExit::InterruptedSubmission,
            |scope, _| {
                await_ready(&dir.join("ready"))?;
                scope.check_active()?;
                ensure!(confirmed, "Not submitted");
                Ok(())
            },
        );
        if confirmed {
            let (_, terminal) = result?;
            assert_eq!(terminal.state, TerminalState::Failed);
            assert_eq!(terminal.facts.termination_signal, Some(libc::SIGKILL));
            assert!(terminal.facts.kill_sent && !terminal.facts.term_sent);
            assert_eq!(
                terminal.facts.verdict(ExitPolicy::Command)?,
                TerminalState::RunnerError
            );
            assert!(TerminalState::read_command(&serde_json::to_value(&terminal)?).is_err());
            assert!(!dir.join("received").try_exists()?);
        } else {
            let error = result.expect_err("A missing submission must not be acknowledged");
            assert!(format!("{error:#}").contains("Not submitted"));
            assert_eq!(fs::read_to_string(dir.join("received"))?, "TERM");
        }
        File::open(dir.join("owner"))?.try_lock()?;
        temp.close()?;
    }
    Ok(())
}

/// A completed process must belong to the selected case, binary and output pair.
#[test]
fn system_case_owns_an_exact_invocation_and_two_streams() -> AnyhowResult<()> {
    const CASE: &str = "verify::terminal::tests::zero_exit_does_not_erase_abnormal_termination";
    let storage = tempfile::tempdir()?;
    let root = storage.path().canonicalize()?;
    let exe = env::current_exe()?;
    let program = exe.to_str().context("Non-UTF8 test program")?;
    let mut spec = CommandSpec::libtest(&exe, &root)?;
    spec.command().args([CASE, "--exact", "--test-threads=1"]);
    let outcome = spec.run(&RunContext::install()?, &root.join("case-terminal"), &[])?;
    assert!(cases::passed(
        &terminal::log(&root.join("case-terminal.stdout"))?,
        CASE
    ));
    let replay = |raw: &Value| -> AnyhowResult<()> {
        let row: ProcessOutcome = decode(serde_json::to_vec(raw)?.as_slice())?;
        row.successful_case(program, "terminal", CASE)
    };
    let record = serde_json::to_value(&outcome)?;
    replay(&record)?;
    for (path, replacement) in [
        ("/argv/0", json!("/tmp/other")),
        ("/argv/1", json!("another_case")),
        ("/log/path", json!(root.join("case-other.stdout"))),
        (
            "/stderr/path",
            json!(root.join("other/case-terminal.stderr")),
        ),
        ("/log/bytes", json!(0)),
        ("/elapsed_seconds", json!(0.0)),
        ("/runner_error", json!("connection closed")),
        ("/kill_sent", json!(true)),
    ] {
        let mut altered = record.clone();
        *altered
            .pointer_mut(path)
            .context("Missing field in worker result")? = replacement;
        assert!(replay(&altered).is_err(), "Accepted {path}");
    }
    Ok(())
}
