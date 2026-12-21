//! A worker's exit code cannot overrule interruption, leaked children or cleanup failures.
use super::{
    evidence::bounded_bytes,
    execution::{self, Interval},
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use chrono::{DateTime, FixedOffset, TimeDelta};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use signal_hook::consts::{SIGINT, SIGTERM};
use std::{
    collections::BTreeSet,
    error::Error as StdError,
    fmt::{Display, Formatter, Result as FmtResult},
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

/// Only these states may be emitted by a process observer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(variant_identifier, rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum TerminalState {
    Passed,
    Failed,
    RunnerError,
    Interrupted,
    EnvironmentStop,
}

impl From<TerminalState> for &'static str {
    fn from(state: TerminalState) -> Self {
        match state {
            TerminalState::Passed => "PASSED",
            TerminalState::Failed => "FAILED",
            TerminalState::RunnerError => "RUNNER_ERROR",
            TerminalState::Interrupted => "INTERRUPTED",
            TerminalState::EnvironmentStop => "ENVIRONMENT_STOP",
        }
    }
}

impl Serialize for TerminalState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str((*self).into())
    }
}

impl Display for TerminalState {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(<&str>::from(*self))
    }
}

/// The observer selects the permitted termination behavior. Never trust a role read from the report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExitPolicy {
    Command,
    Service,
    Reference,
    /// Only the durable installation interruption may issue a deliberate KILL.
    InterruptedSubmission,
}

/// Only the observer's deadline authorizes the specific uncertain-transfer policy.
/// Preserve other recorded environment stops without granting that privilege.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(try_from = "String")]
pub(crate) enum EnvironmentStop {
    Deadline,
    External(String),
}

impl EnvironmentStop {
    const DEADLINE: &'static str = "ENVIRONMENT_DECLARED_OPERATION_TIMEOUT";
}

impl TryFrom<String> for EnvironmentStop {
    type Error = AnyhowError;

    fn try_from(reason: String) -> AnyhowResult<Self> {
        ensure!(!reason.trim().is_empty(), "Empty environment stop");
        Ok(if reason == Self::DEADLINE {
            Self::Deadline
        } else {
            Self::External(reason)
        })
    }
}

impl Display for EnvironmentStop {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(match self {
            Self::Deadline => Self::DEADLINE,
            Self::External(reason) => reason,
        })
    }
}

impl Serialize for EnvironmentStop {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Absence is a malformed record. An explicitly recorded null means the observer saw no event.
fn recorded<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(input)
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ProcessFacts {
    #[serde(deserialize_with = "recorded")]
    pub(crate) exit_code: Option<i32>,
    #[serde(deserialize_with = "recorded")]
    pub(crate) termination_signal: Option<i32>,
    #[serde(deserialize_with = "recorded")]
    pub(crate) external_signal: Option<i32>,
    #[serde(deserialize_with = "recorded")]
    pub(crate) environment_stop: Option<EnvironmentStop>,
    #[serde(deserialize_with = "recorded")]
    pub(crate) runner_error: Option<String>,
    #[serde(deserialize_with = "recorded")]
    pub(crate) cleanup_error: Option<String>,
    pub(crate) unretired_group_members_after_leader_exit: Vec<i32>,
    pub(crate) term_sent: bool,
    pub(crate) kill_sent: bool,
}

impl ProcessFacts {
    /// A fact-only object is closed. A full command has additional fields,
    /// including its separately checked verdict and role-specific arguments.
    pub(super) fn projection(record: &Value) -> AnyhowResult<Self> {
        let fields = record
            .as_object()
            .context("Missing process fact projection")?;
        ensure!(
            fields.keys().all(|key| matches!(
                key.as_str(),
                "exit_code"
                    | "termination_signal"
                    | "external_signal"
                    | "environment_stop"
                    | "runner_error"
                    | "cleanup_error"
                    | "unretired_group_members_after_leader_exit"
                    | "term_sent"
                    | "kill_sent"
            )),
            "Unexpected field in a process fact projection"
        );
        Ok(Self::deserialize(record)?)
    }

    /// Live executions and all replays share failure precedence and Unix wait semantics.
    pub(crate) fn verdict(&self, policy: ExitPolicy) -> AnyhowResult<TerminalState> {
        let leaked = &self.unretired_group_members_after_leader_exit;
        ensure!(
            self.external_signal
                .is_none_or(|n| matches!(n, SIGINT | SIGTERM))
                && self
                    .termination_signal
                    .is_none_or(|n| (1..=127).contains(&n))
                && self.exit_code.is_none_or(|n| (-127..=255).contains(&n))
                && self.exit_code.filter(|n| *n < 0) == self.termination_signal.map(|n| -n)
                && leaked.iter().all(|pid| *pid > 0)
                && leaked.iter().collect::<BTreeSet<_>>().len() == leaked.len()
                && [&self.runner_error, &self.cleanup_error]
                    .into_iter()
                    .all(|item| item.as_ref().is_none_or(|text| !text.trim().is_empty())),
            "Invalid process termination facts"
        );
        if self.external_signal.is_some() {
            return Ok(TerminalState::Interrupted);
        }
        if self.environment_stop.is_some() {
            return Ok(TerminalState::EnvironmentStop);
        }
        if self.runner_error.is_some()
            || self.cleanup_error.is_some()
            || !leaked.is_empty()
            || self.kill_sent != (policy == ExitPolicy::InterruptedSubmission)
            || self.exit_code.is_none()
            || self.term_sent != matches!(policy, ExitPolicy::Service | ExitPolicy::Reference)
        {
            return Ok(TerminalState::RunnerError);
        }
        Ok(match (policy, self.exit_code, self.termination_signal) {
            (ExitPolicy::Command | ExitPolicy::Service, Some(0), None) => TerminalState::Passed,
            (ExitPolicy::InterruptedSubmission, _, Some(libc::SIGKILL)) => TerminalState::Failed,
            (ExitPolicy::InterruptedSubmission, _, _) => TerminalState::RunnerError,
            (ExitPolicy::Reference, _, Some(SIGTERM)) => TerminalState::Failed,
            (ExitPolicy::Reference, _, _) => TerminalState::RunnerError,
            _ => TerminalState::Failed,
        })
    }
}

/// Keep both facts without allocating a diagnostic until it is actually displayed.
#[derive(Debug)]
struct InconsistentExit {
    declared: TerminalState,
    actual: TerminalState,
}

impl Display for InconsistentExit {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(
            f,
            "Command reports {} but the observer recorded {}",
            self.declared, self.actual
        )
    }
}

impl StdError for InconsistentExit {}

impl TerminalState {
    /// Project a failed system or performance invocation without interpreting its diagnostics.
    pub(super) fn failure(error: &AnyhowError) -> (Self, Option<i32>) {
        if let Some(execution::Interrupted(signal)) = error.downcast_ref() {
            (Self::Interrupted, Some(*signal))
        } else if error.is::<EnvironmentStop>() {
            (Self::EnvironmentStop, None)
        } else {
            (Self::Failed, None)
        }
    }

    /// A complete command receipt must carry the verdict of its own wait facts.
    /// Fact-only projections have no state field and are checked by their caller.
    pub(crate) fn read_command(record: &Value) -> AnyhowResult<Self> {
        let declared = Self::deserialize(&record["state"])?;
        let actual = ProcessFacts::deserialize(record)?.verdict(ExitPolicy::Command)?;
        if actual != declared {
            return Err(InconsistentExit { declared, actual }.into());
        }
        Ok(actual)
    }
}

pub(super) fn log(path: &Path) -> AnyhowResult<String> {
    Ok(String::from_utf8(bounded_bytes(
        path,
        execution::LOG_BYTES,
    )?)?)
}

/// A historical wall clock must never be compared to an elapsed monotonic value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MeasurementEnd {
    Monotonic(u64),
    Wall(DateTime<FixedOffset>),
}

impl MeasurementEnd {
    pub(super) fn read(terminal: &Value, previous: Option<Self>) -> AnyhowResult<Self> {
        // A misspelled modern unit cannot fall through to the legacy wall clock.
        ensure!(
            terminal
                .as_object()
                .is_some_and(|record| record.keys().all(|key| {
                    !(key.starts_with("monotonic_") || key.starts_with("elapsed_"))
                        || matches!(key.as_str(), "monotonic_ns" | "elapsed_seconds")
                })),
            "Unknown measurement clock or duration unit"
        );
        let elapsed = terminal["elapsed_seconds"]
            .as_f64()
            .filter(|s| s.is_finite() && *s > 0.0)
            .context("Invalid performance run duration")?;
        if let Some(value) = terminal.get("monotonic_ns") {
            ensure!(
                value.is_object(),
                "Invalid monotonic performance run interval"
            );
            let interval = Interval::deserialize(value)
                .context("Invalid monotonic performance run interval")?;
            interval
                .duration(elapsed)
                .context("Invalid monotonic performance run bounds or duration")?;
            ensure!(
                previous.is_none_or(
                    |prior| matches!(prior,Self::Monotonic(end) if end<=interval.start)
                ),
                "Performance runs overlap or use different recorded clocks"
            );
            return Ok(Self::Monotonic(interval.end));
        }
        let start = DateTime::parse_from_rfc3339(
            terminal["at_utc"]
                .as_str()
                .context("Missing original start time")?,
        )?;
        ensure!(
            previous.is_none_or(|prior| matches!(prior,Self::Wall(end) if end<=start)),
            "Performance runs overlap or use different recorded clocks"
        );
        let micros = (elapsed * 1_000_000.0).round_ties_even();
        ensure!(
            (1.0..i64::MAX as f64).contains(&micros),
            "Invalid performance run duration"
        );
        Ok(Self::Wall(
            start
                .checked_add_signed(TimeDelta::microseconds(micros as i64))
                .context("Invalid endpoint")?,
        ))
    }
}

pub(super) fn read_tests(path: &Path, offset: u64) -> AnyhowResult<(Value, Vec<Value>)> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    ensure!(
        size > offset && size <= execution::LOG_BYTES,
        "Missing or oversized Release test output"
    );
    file.seek(SeekFrom::Start(offset))?;
    let mut stream = BufReader::new(file);
    let mut cases = BTreeSet::new();
    let mut counts = [0u64; 4];
    let mut line = Vec::new();
    let mut position = offset;
    let mut suites = Vec::new();
    let mut invocation = None;
    let mut hasher = Sha256::new();
    loop {
        line.clear();
        let length = (&mut stream)
            .take(1024 * 1024 + 1)
            .read_until(b'\n', &mut line)?;
        if length == 0 {
            break;
        }
        position += length as u64;
        ensure!(
            position <= size && length <= 1024 * 1024,
            "Release test output changed or exceeded bounds"
        );
        let text = String::from_utf8_lossy(&line);
        let raw = &line;
        let line = text.trim_end();
        if let Some(number) = line
            .strip_prefix("running ")
            .and_then(|tail| {
                tail.strip_suffix(" tests")
                    .or_else(|| tail.strip_suffix(" test"))
            })
            .and_then(|n| n.parse::<u64>().ok())
        {
            ensure!(invocation.is_none(), "Overlapping libtest suite boundaries");
            invocation = Some((number, position - length as u64));
        }
        if invocation.is_some() {
            hasher.update(raw);
        }
        if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|v| v.strip_suffix(" ... FAILED"))
        {
            cases.insert(name.to_owned());
        }
        let Some(body) = line.strip_prefix("test result: ") else {
            continue;
        };
        let (status, summary) = body.split_once(". ").context("Invalid libtest result")?;
        ensure!(
            matches!(status, "ok" | "FAILED"),
            "Unexpected test exit {status}"
        );
        let mut fields = summary.split("; ");
        let mut batch = [0; 3];
        for (value, field) in batch.iter_mut().zip([" passed", " failed", " ignored"]) {
            *value = fields
                .next()
                .and_then(|s| s.strip_suffix(field))
                .context("Missing test count")?
                .parse::<u64>()?;
        }
        ensure!(
            (status == "ok") == (batch[1] == 0),
            "Libtest status and failures disagree"
        );
        let range = invocation.take();
        suites.push(json!({"tests":range.map(|item|item.0),"start":range.map(|item|item.1),"end":position,
            "passed":batch[0],"failed":batch[1],"ignored":batch[2],"stdout_sha256":hex::encode(hasher.finalize_reset())}));
        counts[0] += 1;
        for (sum, n) in counts[1..].iter_mut().zip(batch) {
            *sum = sum.checked_add(n).context("Libtest count overflow")?;
        }
    }
    ensure!(
        position == size && invocation.is_none(),
        "Truncated test evidence"
    );
    let mut result =
        json!({"suites":counts[0],"passed":counts[1],"failed":counts[2],"ignored":counts[3]});
    if !cases.is_empty() {
        result["failed_cases"] = json!(cases);
    }
    Ok((result, suites))
}

/// Vitest counts nested suites separately from files. Parameterized cases can legitimately
/// share a title, so retain every assertion in its original file and invocation order.
pub(super) fn checked_unit_tests(unit: &Value) -> AnyhowResult<(u64, u64)> {
    let files = unit["testResults"]
        .as_array()
        .context("Missing Vitest per-file results")?;
    let mut seen = BTreeSet::new();
    let mut count = 0u64;
    for file in files {
        let path = file["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Missing UI test file")?;
        let assertions = file["assertionResults"]
            .as_array()
            .context("Missing UI assertions")?;
        ensure!(
            seen.insert(path) && file["status"] == "passed" && !assertions.is_empty(),
            "Repeated, empty or failed UI file: {path}"
        );
        for assertion in assertions {
            ensure!(
                assertion["status"] == "passed"
                    && assertion["fullName"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty())
                    && assertion["failureMessages"] == json!([]),
                "Incomplete UI assertion in {path}"
            );
            count = count.checked_add(1).context("UI test count overflow")?;
        }
    }
    let suites = unit["numPassedTestSuites"]
        .as_u64()
        .context("Missing UI suite result")?;
    ensure!(
        unit["success"] == true
            && count > 0
            && suites >= files.len() as u64
            && unit["numTotalTestSuites"] == suites
            && unit["numTotalTests"] == count
            && unit["numPassedTests"] == count
            && [
                "numFailedTestSuites",
                "numFailedTests",
                "numPendingTestSuites",
                "numPendingTests",
                "numTodoTests"
            ]
            .iter()
            .all(|key| unit[*key] == 0),
        "Incomplete UI unit tests"
    );
    Ok((suites, count))
}

#[cfg(test)]
mod tests {
    use super::{ExitPolicy, MeasurementEnd, ProcessFacts, TerminalState};
    use anyhow::Result as AnyhowResult;
    use chrono::DateTime;
    use serde::Deserialize;
    use serde_json::{json, Value};
    #[test]
    fn vitest_assertions_are_verified_independently_of_the_summary() -> AnyhowResult<()> {
        let case = json!({"fullName":"parameterized","status":"passed","failureMessages":[]});
        let valid = json!({"success":true,"numTotalTestSuites":2,"numPassedTestSuites":2,"numFailedTestSuites":0,
            "numTotalTests":2,"numPassedTests":2,"numFailedTests":0,"numPendingTestSuites":0,"numPendingTests":0,"numTodoTests":0,
            "testResults":[{"name":"monitor.test.ts","status":"passed","assertionResults":[case,case]}]});
        assert_eq!(super::checked_unit_tests(&valid)?, (2, 2));
        for field in [
            "numTotalTestSuites",
            "numTotalTests",
            "numPendingTestSuites",
            "numPendingTests",
            "numTodoTests",
        ] {
            let mut changed = valid.clone();
            changed[field] = json!(3);
            assert!(super::checked_unit_tests(&changed).is_err(), "{field}");
        }
        let mut skipped = valid;
        skipped["testResults"][0]["assertionResults"][0]["status"] = json!("pending");
        assert!(super::checked_unit_tests(&skipped).is_err());
        Ok(())
    }
    #[test]
    fn command_readback_requires_the_observers_state_and_the_original_wait_facts(
    ) -> AnyhowResult<()> {
        let mut command = json!({"exit_code":0,"termination_signal":null,"external_signal":null,
            "environment_stop":null,"cleanup_error":null,"runner_error":null,
            "unretired_group_members_after_leader_exit":[],"term_sent":false,"kill_sent":false});
        assert!(
            TerminalState::read_command(&command).is_err(),
            "A command must record its state"
        );
        for state in [
            json!(null),
            json!("UNKNOWN"),
            json!("FAILED"),
            json!(0),
            json!({"PASSED":null}),
        ] {
            command["state"] = state;
            assert!(TerminalState::read_command(&command).is_err(), "{command}");
        }
        command["state"] = json!("PASSED");
        assert_eq!(
            TerminalState::read_command(&command)?,
            TerminalState::Passed
        );
        command["exit_code"] = json!(1);
        assert!(TerminalState::read_command(&command).is_err());
        command["state"] = json!("FAILED");
        assert_eq!(
            TerminalState::read_command(&command)?,
            TerminalState::Failed
        );
        command["external_signal"] = json!(15);
        assert!(TerminalState::read_command(&command).is_err());
        command["state"] = json!("INTERRUPTED");
        assert_eq!(
            TerminalState::read_command(&command)?,
            TerminalState::Interrupted
        );
        Ok(())
    }
    #[test]
    fn zero_exit_does_not_erase_abnormal_termination() -> AnyhowResult<()> {
        let outcome = |row: &Value| ProcessFacts::deserialize(row)?.verdict(ExitPolicy::Command);
        let mut row = json!({"exit_code":0,"termination_signal":null,"external_signal":null,"environment_stop":null,
            "cleanup_error":null,"runner_error":null,"unretired_group_members_after_leader_exit":[],"term_sent":false,"kill_sent":false});
        assert!(
            outcome(&json!({"exit_code":0,"unretired_group_members_after_leader_exit":[]}))
                .is_err()
        );
        for key in row.as_object().expect("fact map").keys() {
            let mut missing = row.clone();
            missing.as_object_mut().expect("fact map").remove(key);
            assert!(outcome(&missing).is_err(), "Missing {key} was accepted");
        }
        for (key, bad) in [
            ("termination_signal", json!(15)),
            ("term_sent", json!(true)),
            ("kill_sent", json!(true)),
            ("external_signal", json!(0)),
            ("exit_code", json!(null)),
            ("unretired_group_members_after_leader_exit", json!([24])),
            ("runner_error", json!("")),
            ("cleanup_error", json!(false)),
            ("environment_stop", json!([])),
        ] {
            let mut changed = row.clone();
            changed[key] = bad;
            assert!(
                !outcome(&changed).is_ok_and(|v| v == TerminalState::Passed),
                "{key} erased an abnormal termination"
            );
        }
        let mut signal = row.clone();
        signal["termination_signal"] = json!(15);
        signal["exit_code"] = json!(-15);
        assert_eq!(outcome(&signal)?, TerminalState::Failed);
        signal["termination_signal"] = json!(9);
        assert!(outcome(&signal).is_err());
        assert_eq!(outcome(&row)?, TerminalState::Passed);
        row["cleanup_error"] = json!("unretired");
        assert_eq!(outcome(&row)?, TerminalState::RunnerError);
        row["environment_stop"] = json!("TIMEOUT");
        assert_eq!(outcome(&row)?, TerminalState::EnvironmentStop);
        row["external_signal"] = json!(15);
        assert_eq!(outcome(&row)?, TerminalState::Interrupted);
        assert!(outcome(&json!({"exit_code":0})).is_err());
        Ok(())
    }

    /// R049. A change of clock domain, physical overlap, missing end or wrong duration fails independently.
    #[test]
    fn replay_rejects_overlapping_or_inconsistent_measurements() -> AnyhowResult<()> {
        let initial = json!({"monotonic_ns":{"start":0,"end":10},"elapsed_seconds":1e-8});
        let previous = MeasurementEnd::read(&initial, None)?;
        for (terminal, reason) in [
            (
                json!({"monotonic_ns":{"start":9,"end":19},"elapsed_seconds":1e-8}),
                "runs overlap",
            ),
            (
                json!({"monotonic_ns":{"start":10},"elapsed_seconds":1e-8}),
                "run interval",
            ),
            (
                json!({"monotonic_ns":{"start":10,"end":20},"elapsed_seconds":2}),
                "bounds or duration",
            ),
            (
                json!({"at_utc":"2026-12-04T00:00:00+00:00","elapsed_seconds":1}),
                "different recorded clocks",
            ),
            (
                json!({"monotonic_ns":{"start":10,"end":9},"elapsed_seconds":1e-8}),
                "bounds or duration",
            ),
        ] {
            let error = MeasurementEnd::read(&terminal, Some(previous)).unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
        }
        Ok(())
    }

    /// R050. Historical wall timestamps remain strict about ordering and elapsed time.
    #[test]
    fn original_wall_clock_evidence_cannot_overlap() -> AnyhowResult<()> {
        let first = json!({"at_utc":"2026-12-04T00:00:00+00:00","elapsed_seconds":2});
        let previous = MeasurementEnd::read(&first, None)?;
        for unit in ["monotonic_ms", "monotonic_us", "elapsed_millis"] {
            let mut foreign = first.clone();
            foreign[unit] = json!({"start":1,"end":2});
            assert!(
                MeasurementEnd::read(&foreign, None).is_err(),
                "Unknown time unit {unit}"
            );
        }
        let second = json!({"at_utc":"2026-12-04T00:00:02+00:00","elapsed_seconds":1});
        assert_eq!(
            MeasurementEnd::read(&second, Some(previous))?,
            MeasurementEnd::Wall(DateTime::parse_from_rfc3339("2026-12-04T00:00:03+00:00")?)
        );
        let overlap = json!({"at_utc":"2026-12-04T00:00:01+00:00","elapsed_seconds":1});
        assert!(MeasurementEnd::read(&overlap, Some(previous))
            .unwrap_err()
            .to_string()
            .contains("runs overlap"));
        Ok(())
    }
}
