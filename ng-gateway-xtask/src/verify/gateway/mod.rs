//! Evaluate the samples produced by real hosts, independent peers and broker clients.
use super::evidence::{decode, records};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use std::ops::Range;

mod acquisition;
pub(super) mod admission;
mod assembly;
mod attempts;
mod cohort;
pub(super) mod commissioning;
pub(super) mod coverage;
pub(super) mod delivery;
pub(super) mod dirty;
pub(super) mod driver;
pub(super) mod history;
mod ingress;
pub(super) mod mapping;
mod matrix;
mod method;
mod monitor;
mod mqtt;
mod native;
mod observation;
pub(super) mod pairs;
pub(super) mod preparation;
mod queues;
mod reference;
pub(super) mod resume;
mod retained;
mod review;
mod rounds;
mod samples;
pub(super) mod sdk_mapping;
mod shutdown;
mod snapshot;
mod staging;
mod thermal;
mod trials;

#[derive(Deserialize)]
struct ReferenceProtocol {
    monitor_prefix: String,
    preparation_schema: String,
}
impl ReferenceProtocol {
    fn read() -> AnyhowResult<Self> {
        decode(
            include_bytes!("../../../verification/performance/archive/observer-protocol.json")
                .as_slice(),
        )
    }
}
pub(super) mod windows;
pub(super) mod workbook;

const SECOND: u64 = 1_000_000_000;
const MEASUREMENT_NS: u64 = 20 * SECOND;
/// Function code 03 can return at most 125 holding registers in one response.
const HOLDING_REGISTERS_PER_READ: u32 = 125;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Ord, PartialOrd)]
#[serde(variant_identifier, rename_all = "snake_case")]
pub(super) enum Role {
    Baseline,
    Candidate,
}

impl Serialize for Role {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Candidate => "candidate",
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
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

#[cfg(test)]
#[path = "../../../tests/unit/ingress_decisions.rs"]
mod ingress_decisions;

#[cfg(test)]
#[path = "../../../tests/unit/workload_samples.rs"]
mod workload_samples;
