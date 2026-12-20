//! A replacement consumes one unit of the comparison's shared budget and repeats both roles.
use super::{
    reference::{Scope, Shape},
    Role,
};
use crate::verify::{evidence::Fingerprint, terminal::TerminalState, Comparison};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) const PAIRS: usize = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Admission {
    Silence,
    Collector,
}

impl Admission {
    pub(super) fn for_shape(suite: Comparison, shape: Shape) -> Option<Self> {
        match (shape.scope, shape.points, shape.changed, suite) {
            (
                Scope::FixedDirty,
                10000,
                100,
                Comparison::Foundation | Comparison::Collection | Comparison::Lifecycle,
            ) => Some(Self::Silence),
            (Scope::FixedDirty, 1000, 100, Comparison::Foundation | Comparison::Collection) => {
                Some(Self::Collector)
            }
            _ => None,
        }
    }
    pub(super) fn field(self) -> &'static str {
        match self {
            Self::Silence => "discarded_baseline_input_loss",
            Self::Collector => "discarded_original_collector_failure",
        }
    }
}

#[derive(Default)]
pub(super) struct Budget {
    used: usize,
    digests: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Attempt {
    pub(super) shape: Shape,
    pub(super) pair: usize,
    pub(super) attempt: usize,
    pub(super) role: Role,
}

impl Attempt {
    pub(super) fn name(self) -> String {
        let suffix = if self.attempt > 1 {
            format!("-attempt-{}", self.attempt)
        } else {
            String::new()
        };
        format!(
            "{}-{}{suffix}-{}",
            self.shape.label(),
            self.pair,
            self.role.name()
        )
    }
}

impl Role {
    pub(super) fn order(n: usize) -> [Self; 2] {
        if n % 2 == 1 {
            [Self::Baseline, Self::Candidate]
        } else {
            [Self::Candidate, Self::Baseline]
        }
    }
}

impl Budget {
    fn check(&mut self, value: &Value) -> AnyhowResult<()> {
        for field in ["dirty_sha256", "broker_sha256", "ingress_sha256"] {
            ensure!(
                self.digests
                    .insert(<&str>::from(Fingerprint::try_from(&value[field])?).to_owned()),
                "Reused original dirty observation: {field}"
            );
        }
        Ok(())
    }
}

/// A replay traverses the physical attempt stream, then checks its original rejection log.
pub(super) fn collect(
    suite: Comparison,
    shape: Shape,
    budget: &mut Budget,
    recorded: Option<&Value>,
    mut read: impl FnMut(Attempt) -> AnyhowResult<Value>,
) -> AnyhowResult<Value> {
    ensure!(suite != Comparison::Delivery, "Wrong dirty suite");
    let cause = Admission::for_shape(suite, shape);
    if let Some(original) = recorded {
        for flag in [Admission::Silence, Admission::Collector] {
            ensure!(
                original.get(flag.field()).is_none() || cause == Some(flag),
                "Invalid baseline input-loss replacement roster"
            );
        }
    }
    let mut discarded = Vec::new();
    let mut pairs = Vec::new();
    'pairs: for pair in 1..=PAIRS {
        let order = Role::order(pair);
        let mut attempt = 1;
        loop {
            let mut results = json!({});
            let mut passed = true;
            let mut candidate_ok = false;
            for role in order {
                let ticket = Attempt {
                    shape,
                    pair,
                    attempt,
                    role,
                };
                let value = read(ticket).with_context(|| format!("Observe {}", ticket.name()))?;
                let success = TerminalState::deserialize(&value["state"])? == TerminalState::Passed;
                if success {
                    ensure!(
                        i32::deserialize(&value["exit_code"])? == 0,
                        "Contradictory dirty observation for {role:?}"
                    );
                    budget.check(&value)?;
                }
                if role == Role::Candidate {
                    candidate_ok = success;
                }
                passed &= success;
                results[role.name()] = value;
            }
            let original = &results["baseline"];
            let candidate = &results["candidate"];
            if let Some(allowed) = cause.filter(|condition| {
                condition.admitted(original) && candidate_ok && budget.used < PAIRS
            }) {
                let entry = json!({"pair":pair,"attempt":attempt,"order":order,"baseline":original,"candidate":candidate});
                if let Some(previous) = recorded {
                    ensure!(
                        previous[allowed.field()].get(discarded.len()) == Some(&entry),
                        "Dirty replay omitted or replaced a rejected pair"
                    );
                }
                budget.used += 1;
                discarded.push(entry);
                attempt += 1;
                continue;
            }
            pairs.push(json!({"pair":pair,"order":order,"attempt":attempt,"results":results}));
            if !passed {
                break 'pairs;
            }
            break;
        }
    }
    let mut report = serde_json::to_value(shape)?;
    report["pairs"] = json!(pairs);
    if !discarded.is_empty() {
        report[cause.context("Unexpected replacement")?.field()] = json!(discarded);
    }
    if let Some(previous) = recorded {
        ensure!(
            previous["pairs"] == report["pairs"]
                && [Admission::Silence, Admission::Collector]
                    .into_iter()
                    .all(|kind| previous.get(kind.field()) == report.get(kind.field())),
            "Dirty replay omitted or replaced an original attempt"
        );
    }
    Ok(report)
}

#[cfg(test)]
#[path = "../../../../tests/unit/paired_replacements.rs"]
mod tests;
