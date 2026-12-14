//! Evaluate the samples produced by real hosts, independent peers and broker clients.
use super::evidence::{read_json, records};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{ops::Range, path::PathBuf};

pub(super) mod admission;
pub(super) mod coverage;
pub(super) mod delivery;
pub(super) mod dirty;
mod ingress;
pub(super) mod mapping;
mod monitor;
mod native;
pub(super) mod pairs;
pub(super) mod preparation;
mod snapshot;

const SECOND: u64 = 1_000_000_000;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Role {
    Baseline,
    Candidate,
}

#[derive(Clone, Copy, Deserialize)]
pub(super) struct Window {
    warmup_seconds: u64,
    measurement_seconds: u64,
}

impl Window {
    fn bounds(self, origin: u64) -> AnyhowResult<Range<u64>> {
        let start = self
            .warmup_seconds
            .checked_mul(SECOND)
            .and_then(|n| origin.checked_add(n))
            .context("Invalid warmup")?;
        let end = self
            .measurement_seconds
            .checked_mul(SECOND)
            .and_then(|n| start.checked_add(n))
            .context("Invalid measurement duration")?;
        ensure!(start < end, "Empty measurement");
        Ok(start..end)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Observation {
    Ingress {
        path: PathBuf,
        window: Window,
    },
    Distribution {
        samples: Vec<u64>,
    },
    Monitor {
        directory: PathBuf,
        role: Role,
        clients: usize,
        window: Window,
    },
    Snapshot {
        directory: PathBuf,
        devices: [u64; 2],
        role: Role,
        window: Window,
    },
    Native {
        path: PathBuf,
        role: Role,
        points: u64,
        window: Window,
        ingress: Value,
        installed: bool,
    },
}

fn number(field: &str) -> AnyhowResult<u64> {
    ensure!(
        !field.is_empty() && field.len() <= 20 && field.bytes().all(|c| c.is_ascii_digit()),
        "Invalid unsigned decimal"
    );
    Ok(field.parse()?)
}

fn distribution(mut values: Vec<u64>) -> AnyhowResult<Value> {
    ensure!(!values.is_empty(), "No latency samples");
    values.sort_unstable();
    let percentile = |q: usize| values[(q * values.len()).div_ceil(100) - 1];
    Ok(
        json!({"p50_ns":percentile(50),"p95_ns":percentile(95),"p99_ns":percentile(99),"p100_ns":percentile(100)}),
    )
}

fn total(sum: &mut u64, delta: u64) -> AnyhowResult<()> {
    *sum = sum.checked_add(delta).context("Counter overflow")?;
    Ok(())
}

pub(super) fn observe(observation: Observation) -> AnyhowResult<Value> {
    match observation {
        Observation::Ingress { path, window } => ingress::measure(&path, window),
        Observation::Distribution { samples } => distribution(samples),
        Observation::Monitor {
            directory,
            role,
            clients,
            window,
        } => monitor::measure(&directory, role, clients, window),
        Observation::Snapshot {
            directory,
            devices,
            role,
            window,
        } => snapshot::measure(&directory, devices, role, window),
        Observation::Native {
            path,
            role,
            points,
            window,
            ingress,
            installed,
        } => native::measure(&path, role, points, window, &ingress, installed),
    }
}
