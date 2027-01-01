//! Bounded, measurement-only record of the two real latest-state ledger
//! boundaries. The independent subscriber remains the receipt authority.

use super::canonical_batch::CanonicalPointEntry;
use ng_gateway_models::{sample::SampleUpdateKind, value::NGValue};
use parking_lot::Mutex;
use rustix::time::{clock_gettime, ClockId};
use std::{
    env,
    fs::File,
    io::{Error as IoError, Result as StdResult, Write},
    ops::Range,
    path::PathBuf,
    sync::OnceLock,
};

const OUTPUT: &str = "NG_MEASURE_COMMISSIONING_HANDOFF";
// Fixed one-million-record cap, including pre-transport size refusals.
// Never drop evidence to keep a workload within the allowance.
const RECORD_BYTES: usize = 26;
const MAX_BYTES: usize = 2 * 1000 * 250 * 2 * RECORD_BYTES;
static TRACE: OnceLock<Option<Handoff>> = OnceLock::new();

struct Records {
    data: Vec<u8>,
    failed: bool,
}

pub(super) struct Handoff {
    path: PathBuf,
    records: Mutex<Records>,
}

/// Only an observed prior owner can prove that this particular sample
/// superseded an earlier one. Selection never supersedes an admission.
enum Boundary<'a> {
    Admitted(Option<&'a CanonicalPointEntry>),
    Selected,
}

/// Owned by the exact delivery attempt until its fenced result is accepted.
/// A split is allowed only when the encoder explicitly certified no send.
pub(super) struct Selected {
    trace: &'static Handoff,
    bytes: Range<usize>,
}

#[repr(u8)]
pub(super) enum Outcome {
    UnsentSplit = 1,
    Acknowledged = 2,
}

impl Selected {
    pub(super) fn finish(self, outcome: Outcome) {
        let mut state = self.trace.records.lock();
        let Some(records) = state.data.get_mut(self.bytes) else {
            state.failed = true;
            return;
        };
        let disposition = outcome as u8;
        let (records, residual) = records.as_chunks_mut::<RECORD_BYTES>();
        if !residual.is_empty() {
            state.failed = true;
            return;
        }
        for record in records {
            if record[22] != 2 || record[23] != 0 {
                state.failed = true;
                return;
            }
            record[23] = disposition;
        }
    }
}

impl Handoff {
    pub(super) fn active() -> Option<&'static Self> {
        TRACE
            .get_or_init(|| {
                let path = PathBuf::from(env::var_os(OUTPUT)?);
                let mut data = Vec::new();
                let failed = data.try_reserve_exact(MAX_BYTES).is_err();
                Some(Self {
                    path,
                    records: Mutex::new(Records { data, failed }),
                })
            })
            .as_ref()
    }

    pub(super) fn admit<'a>(
        &self,
        destination: Option<(i32, u64)>,
        rows: impl Iterator<Item = (&'a CanonicalPointEntry, Option<&'a CanonicalPointEntry>)>,
    ) {
        self.capture(
            destination,
            rows.map(|(current, old)| (current, Boundary::Admitted(old))),
        );
    }

    pub(super) fn select<'a>(
        &'static self,
        destination: Option<(i32, u64)>,
        rows: impl Iterator<Item = &'a CanonicalPointEntry>,
    ) -> Option<Selected> {
        let bytes = self.capture(destination, rows.map(|row| (row, Boundary::Selected)));
        (!bytes.is_empty()).then_some(Selected { trace: self, bytes })
    }

    /// No values or envelopes are cloned. Complete the bounded critical
    /// section before handing data to a native client.
    fn capture<'a>(
        &self,
        destination: Option<(i32, u64)>,
        points: impl Iterator<Item = (&'a CanonicalPointEntry, Boundary<'a>)>,
    ) -> Range<usize> {
        let mut rows = self.records.lock();
        let start = rows.data.len();
        if rows.failed {
            return 0..0;
        }
        let Some((app, 1)) = destination else {
            rows.failed = true;
            return 0..0;
        };
        let clock = clock_gettime(ClockId::Monotonic);
        let now = clock.tv_sec as u64 * 1_000_000_000 + clock.tv_nsec as u64;
        for (point, boundary) in points {
            if point.sample.update_kind != SampleUpdateKind::Observation {
                continue;
            }
            let Some(NGValue::Int16(value)) = point.sample.value.as_ref() else {
                rows.failed = true;
                return 0..0;
            };
            let (tag, previous) = match boundary {
                Boundary::Selected => (2, 0_i16),
                Boundary::Admitted(Some(old))
                    if old.sample.update_kind == SampleUpdateKind::Observation =>
                {
                    let Some(NGValue::Int16(replaced)) = old.sample.value.as_ref() else {
                        rows.failed = true;
                        return 0..0;
                    };
                    if old.point_key != point.point_key
                        || old.device_key != point.device_key
                        || old.sample.point_id != point.sample.point_id
                        || old.device_id != point.device_id
                        || old.token.origin != point.token.origin
                        || !old.token.precedes(&point.token)
                    {
                        rows.failed = true;
                        return 0..0;
                    }
                    (3, *replaced)
                }
                Boundary::Admitted(_) => (1, 0),
            };
            if rows.data.len() > MAX_BYTES - RECORD_BYTES
                || point.device_name.as_ref() != "RTU_0_0"
                || point.device_id <= 0
                || point
                    .token
                    .origin
                    .config_epoch
                    .map(ng_gateway_models::generation::ConfigEpoch::get)
                    != Some(1)
                || point
                    .token
                    .origin
                    .session_epoch
                    .map(ng_gateway_models::generation::SessionEpoch::get)
                    != Some(1)
            {
                rows.failed = true;
                return 0..0;
            }
            let record = &mut rows.data;
            record.extend(now.to_le_bytes());
            record.extend(app.to_le_bytes());
            record.extend(point.device_id.to_le_bytes());
            record.extend(point.sample.point_id.to_le_bytes());
            record.extend(value.to_le_bytes());
            record.extend([tag, 0]);
            record.extend(previous.to_le_bytes());
        }
        start..rows.data.len()
    }
}

/// Flush only after the destination owners have joined.
pub fn write() -> StdResult<()> {
    if env::var_os(OUTPUT).is_none() {
        return Ok(());
    }
    let owner = TRACE
        .get()
        .and_then(Option::as_ref)
        .ok_or_else(|| IoError::other("No measured latest-state owner"))?;
    let entries = owner.records.lock();
    if entries.failed || entries.data.is_empty() {
        return Err(IoError::other("Invalid or incomplete measurement handoff"));
    }
    let mut out = File::create_new(&owner.path)?;
    out.write_all(b"NGOUT003")?;
    out.write_all(&entries.data)
}
