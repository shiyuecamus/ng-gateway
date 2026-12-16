//! Decode the outcome of each intended gate before checking its domain evidence.
use super::{Coverage, Fingerprint, Gate, Scope, TerminalState};
use anyhow::{ensure, Context, Result as AnyhowResult};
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
pub(super) struct Call<'a> {
    pub(super) command: &'a str,
    pub(super) state: Disposition,
    pub(super) coverage: Coverage,
    #[serde(deserialize_with = "Option::deserialize")]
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
    detail: Option<&'a str>,
    error: Option<IgnoredAny>,
    assembly_failure: Option<IgnoredAny>,
}

#[derive(Debug)]
pub(super) struct Inventory<'a> {
    pub(super) calls: BTreeMap<Gate, (Call<'a>, &'a Value)>,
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
        for row in super::rows(result, "commands")? {
            let call = Call::deserialize(row).context("Malformed gate result")?;
            let gate = Gate::try_from(call.command)
                .context("Unknown command in current command result set")?;
            ensure!(
                intended.contains(&gate) && calls.insert(gate, (call, row)).is_none(),
                "Duplicate or foreign gate {gate:?} in current command result set"
            );
        }
        ensure!(
            calls.len() == intended.len(),
            "Mismatched current command result set / complete command inventory"
        );
        let release =
            Release::deserialize(&result["release"]).context("Missing shared Release outcome")?;
        match release.state {
            Disposition::Unverified => {
                ensure!(
                    release.cargo_events_sha256.is_none()
                        && release.detail.is_some_and(|s| !s.trim().is_empty())
                        && calls.values().all(|(c, _)| c.state == Disposition::NotRun
                            && c.coverage == Coverage::Incomplete
                            && c.exit_code.is_none()),
                    "Unverified workspace Release cannot support verified command results"
                );
            }
            Disposition::Observed(status) => {
                ensure!(
                    matches!(
                        (status, release.exit_code),
                        (TerminalState::Passed, Some(0)) | (TerminalState::Failed, Some(1..=255))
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
