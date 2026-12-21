//! Decode the outcome of each intended gate before checking its domain evidence.
use super::{Coverage, Fingerprint, Gate, Scope, TerminalState};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{
    de::{value::BorrowedStrDeserializer, IgnoredAny},
    Deserialize, Deserializer,
};
use serde_json::Value;
use std::collections::BTreeMap;

/// A gate that never acquired an observation must not invent a process result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Disposition {
    NotRun,
    Unverified,
    Observed(TerminalState),
}

impl<'de> Deserialize<'de> for Disposition {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let word = <&'de str>::deserialize(input)?;
        match word {
            "NOT_RUN" => Ok(Self::NotRun),
            "UNVERIFIED" => Ok(Self::Unverified),
            _ => TerminalState::deserialize(BorrowedStrDeserializer::new(word)).map(Self::Observed),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Invocation<'a> {
    command: &'a str,
    state: Disposition,
    coverage: Coverage,
    #[serde(deserialize_with = "Option::deserialize")]
    exit_code: Option<i32>,
    detail: Option<&'a str>,
}

impl Invocation<'_> {
    /// The row position is the published inventory order, independent of the execution order.
    fn validate(&self, expected: Gate) -> AnyhowResult<()> {
        ensure!(self.command == expected.command(),
            "Duplicate, misplaced or foreign gate in current command result set, not the normal CLI for {expected:?}");
        let valid = match self.state {
            Disposition::NotRun => {
                self.coverage == Coverage::Incomplete
                    && self.exit_code.is_none()
                    && self.detail.is_none()
            }
            Disposition::Unverified => {
                self.coverage == Coverage::Incomplete
                    && self.exit_code.is_none()
                    && self.detail.is_some_and(|s| !s.trim().is_empty())
            }
            Disposition::Observed(TerminalState::Passed) => {
                self.coverage == Coverage::Complete && self.exit_code == Some(0)
            }
            Disposition::Observed(TerminalState::Failed) => {
                self.coverage == Coverage::Incomplete
                    && matches!(self.exit_code, Some(-127..=-1 | 1..=255))
            }
            Disposition::Observed(
                TerminalState::Interrupted
                | TerminalState::RunnerError
                | TerminalState::EnvironmentStop,
            ) => {
                self.coverage == Coverage::Incomplete
                    && self
                        .exit_code
                        .is_none_or(|code| (-127..=255).contains(&code))
            }
        };
        ensure!(
            valid,
            "Contradictory coverage, state or exit for {expected:?}: did not finish successfully"
        );
        Ok(())
    }
}

/// The original row and its successful report identity cannot be paired by command text later.
#[derive(Debug)]
pub(in crate::verify) struct Call<'a> {
    pub(in crate::verify) row: &'a Value,
    pub(in crate::verify) original: Option<Fingerprint<'a>>,
    pub(super) state: Disposition,
    pub(super) exit_code: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Release<'a> {
    pub(super) state: Disposition,
    pub(super) exit_code: Option<i32>,
    #[serde(borrow, deserialize_with = "Option::deserialize")]
    cargo_events_sha256: Option<Fingerprint<'a>>,
    #[serde(borrow)]
    pub(super) source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    pub(super) receipt_sha256: Option<Fingerprint<'a>>,
    detail: Option<&'a str>,
    error: Option<IgnoredAny>,
    assembly_failure: Option<IgnoredAny>,
}

#[derive(Debug)]
pub(in crate::verify) struct Inventory<'a> {
    pub(in crate::verify) calls: BTreeMap<Gate, Call<'a>>,
    pub(super) release: Release<'a>,
}

impl<'a> Inventory<'a> {
    pub(super) fn read(result: &'a Value, scope: Scope) -> AnyhowResult<Self> {
        let suite = scope.name();
        ensure!(
            Scope::deserialize(&result["suite"])? == scope,
            "Scoped results cannot certify {suite}"
        );
        ensure!(
            result.get("error").is_none_or(Value::is_null),
            "{suite} run reported an error"
        );
        ensure!(
            [
                "cleanup_error",
                "failure",
                "interruption",
                "frozen_nonperformance"
            ]
            .iter()
            .all(|k| result.get(*k).is_none())
                && result
                    .get("input_changes")
                    .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)),
            "Mixed source or inputs changed during the recorded run"
        );
        let mut calls = BTreeMap::new();
        let intended = scope.gates();
        let rows = super::rows(result, "commands")?;
        ensure!(
            rows.len() == intended.len(),
            "Mismatched current command result set / complete command inventory"
        );
        for (&gate, row) in intended.iter().zip(rows) {
            ensure!(row.is_object(), "Expected a named gate result for {gate:?}");
            let invocation = Invocation::deserialize(row).context("Malformed gate result")?;
            invocation.validate(gate)?;
            let call = Call {
                row,
                original: None,
                state: invocation.state,
                exit_code: invocation.exit_code,
            };
            ensure!(
                calls.insert(gate, call).is_none(),
                "Duplicate gate {gate:?} in the selected inventory"
            );
        }
        let raw = &result["release"];
        ensure!(raw.is_object(), "Missing shared Release outcome");
        let release = Release::deserialize(raw).context("Missing shared Release outcome")?;
        let producer = raw
            .get("producer")
            .map(|process| {
                let state = TerminalState::read_command(process)?;
                let exit = Option::<i32>::deserialize(&process["exit_code"])?;
                ensure!(
                    raw.get("exit_code").is_some() && release.exit_code == exit,
                    "Release exit differs from its original process"
                );
                Ok::<_, AnyhowError>(state)
            })
            .transpose()?;
        match release.state {
            Disposition::Unverified => {
                ensure!(
                    release.cargo_events_sha256.is_none()
                        && release.detail.is_some_and(|s| !s.trim().is_empty())
                        && match producer {
                            Some(state) => state == TerminalState::Passed,
                            None => raw.get("exit_code").is_none(),
                        }
                        && calls.values().all(|call| call.state == Disposition::NotRun),
                    "Unverified workspace Release cannot support verified command results"
                );
            }
            Disposition::Observed(status) => {
                ensure!(
                    matches!(
                        (status, release.exit_code, producer),
                        (TerminalState::Passed, Some(0), None)
                            | (TerminalState::Failed, Some(-127..=-1 | 1..=255), Some(TerminalState::Failed))
                    ) && release.cargo_events_sha256.is_some(),
                    "Missing shared Release outcome"
                );
                ensure!(
                    status != TerminalState::Passed
                        || (release.detail.is_none()
                            && release.error.is_none()
                            && release.assembly_failure.is_none()),
                    "Successful Release carries a failure"
                );
            }
            Disposition::NotRun => anyhow::bail!("No shared Release attempt"),
        }
        Ok(Self { calls, release })
    }
}
