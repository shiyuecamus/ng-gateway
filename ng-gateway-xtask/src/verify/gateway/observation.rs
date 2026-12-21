//! Decode the process and measurement facts selected by the registered coordinate.
use super::{
    acquisition::Workload as Host, assembly::Product, ingress, matrix::Coordinate,
    thermal::History, Role, MEASUREMENT_NS,
};
use crate::verify::{
    evidence::Fingerprint,
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "SCREAMING_SNAKE_CASE")]
pub(super) enum State {
    Passed,
    Observed,
    Failed,
}

/// Every workload has its own remaining protocol. Only this envelope is shared.
#[derive(Deserialize)]
pub(super) struct Identity<'a> {
    state: State,
    exit_code: i32,
    error: Option<IgnoredAny>,
    #[serde(borrow)]
    pub(super) source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    pub(super) cargo_events_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    pub(super) products: BTreeMap<Product, Fingerprint<'a>>,
}

impl Identity<'_> {
    pub(super) fn check(&self, key: Coordinate, sample: &Value) -> AnyhowResult<()> {
        let zero = matches!(key, Coordinate::Host(Host::Zero(_)));
        let mapped = matches!(key, Coordinate::Mapping(_));
        let monitor = matches!(key, Coordinate::Host(Host::Monitor(_)));
        let preparation = key == Coordinate::Host(Host::Preparation);
        ensure!(
            self.error.is_none()
                && self.exit_code == 0
                && self.state == if zero { State::Observed } else { State::Passed },
            "Contradictory workload terminal"
        );
        // Even a null alternative would make the owner or clock domain ambiguous.
        ensure!(
            sample.get("execution").is_some() != mapped
                && sample.get("actor").is_some() != mapped
                && sample.get("window_proof").is_some() == (mapped || monitor)
                && sample.get("process").is_some() == (mapped || zero)
                && sample.get("process_resources").is_some() == preparation
                && sample.get("resources").is_some() == !(preparation || zero)
                && sample.get("window_ns").is_some() == !(preparation || zero)
                && sample.get("real_modbus_reads").is_some() != mapped,
            "Wrong clock or process fields for {}",
            key.label()
        );
        let facts = if mapped {
            &sample["process"]
        } else {
            &sample["actor"]
        };
        ensure!(
            ProcessFacts::deserialize(facts)?.verdict(ExitPolicy::Command)?
                == TerminalState::Passed,
            "Sampled process belongs to another product or has no successful terminal"
        );
        Ok(())
    }
}

/// The observer and child clocks have unrelated origins. Only their individual
/// durations can be compared with the measured interval.
#[derive(Clone, Copy)]
pub(super) enum Span {
    Measured(u64),
    Interrupted,
}

impl Span {
    pub(super) fn measured(key: Coordinate, duration: u64) -> AnyhowResult<Self> {
        ensure!(
            duration >= MEASUREMENT_NS
                && (key == Coordinate::Host(Host::Preparation) || duration == MEASUREMENT_NS),
            "Different scored measurement duration"
        );
        Ok(Self::Measured(duration))
    }

    pub(super) fn covers(self, start: u64, end: u64) -> bool {
        start > 0
            && end.checked_sub(start).is_some_and(|elapsed| match self {
                Self::Measured(required) => elapsed >= required,
                Self::Interrupted => elapsed > 0,
            })
    }
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
pub(super) struct Clock<'a> {
    pub(super) start_ns: u64,
    pub(super) end_ns: u64,
    #[serde(borrow)]
    pub(super) terminal_sha256: Fingerprint<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Resource<'a> {
    monotonic_ns: &'a str,
    cpu_time_ns: u64,
    pub(super) threads: u64,
    pub(super) rss_bytes: u64,
    pub(super) open_file_descriptors: u64,
    thermal_state: &'a str,
}

impl Resource<'_> {
    fn clock(&self) -> AnyhowResult<u64> {
        ensure!(
            !self.thermal_state.trim().is_empty()
                && self.threads > 0
                && self.rss_bytes > 0
                && self.open_file_descriptors > 0
                && self.monotonic_ns.bytes().all(|b| b.is_ascii_digit()),
            "Incomplete process or thermal observations"
        );
        self.monotonic_ns
            .parse()
            .context("Invalid resource sample clock")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Resources<'a> {
    #[serde(borrow)]
    start: Resource<'a>,
    #[serde(borrow)]
    pub(super) end: Resource<'a>,
}

impl<'a> Resources<'a> {
    pub(super) fn review(&self, history: &mut History, span: Span) -> AnyhowResult<()> {
        for state in self.thermal() {
            history.observe(state)?;
        }
        self.verify_span(span)
    }

    /// Raw resource samples and published windows share the same clock contract.
    pub(super) fn verify_span(&self, span: Span) -> AnyhowResult<()> {
        let start = self.start.clock()?;
        let end = self.end.clock()?;
        ensure!(
            span.covers(start, end) && self.start.cpu_time_ns <= self.end.cpu_time_ns,
            "Short or reversed process samples"
        );
        Ok(())
    }

    pub(super) fn thermal(&self) -> [&'a str; 2] {
        [self.start.thermal_state, self.end.thermal_state]
    }
}

#[derive(Deserialize)]
pub(super) struct ChangeWindow<'a> {
    configured_points: u32,
    exit_code: i32,
    pub(super) window_ns: u64,
    pub(super) accepted_points: u64,
    changed_points: u64,
    pub(super) confirmed_dirty_points: u64,
    pub(super) replacement_count: u64,
    #[serde(borrow)]
    pub(super) resources: Resources<'a>,
}

impl<'a> ChangeWindow<'a> {
    /// Each scored change is either confirmed or superseded, never both.
    pub(super) fn read(row: &'a Value, points: u32, changed: u32) -> AnyhowResult<Self> {
        let sample = Self::deserialize(row).context("Missing fixed-change window measurements")?;
        sample
            .resources
            .verify_span(Span::Measured(MEASUREMENT_NS))?;
        ensure!(
            sample.exit_code == 0
                && row.get("error").is_none()
                && row.get("superseded_ids").is_none()
                && sample.window_ns == MEASUREMENT_NS
                && sample.configured_points == points
                && sample.accepted_points >= sample.changed_points
                && sample.confirmed_dirty_points > 0
                && sample.changed_points.is_multiple_of(u64::from(changed))
                && sample
                    .confirmed_dirty_points
                    .checked_add(sample.replacement_count)
                    == Some(sample.changed_points),
            "Inconsistent change window {points}/{changed}"
        );
        Ok(sample)
    }
}

#[derive(Deserialize)]
pub(super) struct Ingress {
    pub(super) accepted: u64,
    pub(super) duration_ns: u64,
    failed: u64,
    allocation_requests: u64,
    allocated_bytes: u64,
    coverage_checks: u64,
    coverage_dispositions: u64,
    p99_ns: u64,
    #[serde(rename = "point_key_copy_bytes")]
    _point_key_copy_bytes: u64,
}

impl Ingress {
    pub(super) fn verify(&self) -> AnyhowResult<()> {
        ingress::allocations(self.allocation_requests, self.allocated_bytes)?;
        ensure!(
            self.failed == 0
                && self.duration_ns == MEASUREMENT_NS
                && self.accepted > 0
                && self.p99_ns > 0
                && self.coverage_checks == self.accepted
                && self.coverage_dispositions == self.accepted,
            "Invalid retained collection window"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Throughput {
    accepted_samples: u64,
    window_ns: u64,
}

#[derive(Deserialize)]
pub(super) struct Preparation<'a> {
    role: Role,
    throughput: Throughput,
    #[serde(borrow)]
    pub(super) preparation_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    counters_sha256: [Fingerprint<'a>; 2],
    thermal_observations: [&'a str; 2],
    allocation_complete: bool,
    failures: BTreeMap<&'a str, IgnoredAny>,
}

impl Preparation<'_> {
    pub(super) fn check(&self, role: Role, resources: &Resources<'_>) -> AnyhowResult<u64> {
        ensure!(
            self.role == role
                && self.thermal_observations == resources.thermal()
                && self.allocation_complete
                && self.failures.is_empty()
                && self.throughput.accepted_samples > 0
                && self.counters_sha256[0] != self.counters_sha256[1],
            "Unverified preparation stage"
        );
        Ok(self.throughput.window_ns)
    }
}

#[derive(Deserialize)]
pub(super) struct Mqtt<'a> {
    #[serde(borrow)]
    pub(super) observation: Traffic<'a>,
    #[serde(borrow)]
    pub(super) server: Broker<'a>,
}

#[derive(Deserialize)]
pub(super) struct Traffic<'a> {
    #[serde(borrow)]
    pub(super) observer_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    pub(super) relay_terminal_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    pub(super) client_terminal_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    pub(super) broker_log_sha256: Fingerprint<'a>,
}

#[derive(Deserialize)]
pub(super) struct Broker<'a> {
    pub(super) container: &'a str,
}

#[cfg(test)]
mod tests {
    use super::{Clock, Coordinate, Host, Identity, Preparation, Resources, Role};
    use anyhow::Result as AnyhowResult;
    use serde::Deserialize;
    use serde_json::{json, Value};

    #[test]
    fn preparation_cannot_report_a_foreign_clock_or_the_other_side() -> AnyhowResult<()> {
        let edge = |time: u64| {
            json!({"monotonic_ns":time.to_string(),"cpu_time_ns":0,
            "threads":1,"rss_bytes":10,"open_file_descriptors":2,"thermal_state":"steady"})
        };
        let mut data = json!({"role":"candidate","process_resources":{"start":edge(1),"end":edge(20_000_000_001)},
            "state":"PASSED","exit_code":0,"products":{"host":"1".repeat(64),"image":"2".repeat(64)},
            "actor":{"exit_code":0,"termination_signal":null,"external_signal":null,"environment_stop":null,
            "runner_error":null,"cleanup_error":null,"term_sent":false,"kill_sent":false,"unretired_group_members_after_leader_exit":[]},
            "execution":{},"real_modbus_reads":[],"source_sha256":"3".repeat(64),"cargo_events_sha256":"4".repeat(64),
            "allocation_complete":true,"failures":{},"thermal_observations":["steady","steady"],
            "throughput":{"window_ns":20_000_000_000_u64,"accepted_samples":1},
            "preparation_sha256":"5".repeat(64),"counters_sha256":["a".repeat(64),"b".repeat(64)]});
        let inspect = |item: &Value| -> AnyhowResult<u64> {
            Identity::deserialize(item)?.check(Coordinate::Host(Host::Preparation), item)?;
            Preparation::deserialize(item)?.check(
                Role::Candidate,
                &Resources::deserialize(&item["process_resources"])?,
            )
        };
        assert_eq!(inspect(&data)?, 20_000_000_000);
        for (field, invalid) in [
            ("role", json!("baseline")),
            ("role", Value::Null),
            ("throughput", json!({"window_ns":1})),
            ("window_proof", json!({})),
            ("resources", Value::Null),
            ("execution", Value::Null),
        ] {
            let mut changed = data.clone();
            changed[field] = invalid;
            if field == "execution" {
                assert!(Clock::deserialize(&changed[field]).is_err());
            } else {
                assert!(inspect(&changed).is_err(), "{field}");
            }
        }
        data["process_resources"]["start"]["rss_bytes"] = Value::Null;
        assert!(inspect(&data).is_err());
        Ok(())
    }
}
