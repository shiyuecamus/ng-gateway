//! Observe the registered mapped-Modbus workload at the actual source and sink owners.
//! The optional capture reserves a finite row arena. Disk I/O happens after shutdown.

use crate::{
    northward::canonical_batch::CanonicalPointEntry,
    southward::state::{
        pages::SlotValue,
        snapshot::{DefaultStateVersion, SlotView},
    },
};
use ng_gateway_models::{
    key::PointKey,
    sample::{time::SourceTimeStatus, Freshness, SampleUpdateKind, SourceQuality},
    snapshot::RevisionPair,
    value::{data_type::DataType, NGValue},
};
use parking_lot::{Mutex, MutexGuard};
use std::{
    env,
    fs::File,
    io::{BufWriter, Error as IoError, Result as StdResult, Write},
    mem::{size_of, take},
    path::PathBuf,
    sync::{Arc, OnceLock},
};

const MAX_ROWS: usize = 65_536;
static CAPTURE: OnceLock<Option<MappingDeliveryTrace>> = OnceLock::new();

pub(crate) struct MappingDeliveryTrace {
    destination: PathBuf,
    records: Mutex<Records>,
}

pub(crate) struct Records {
    rows: Vec<Row>,
    failure: Option<&'static str>,
}

enum Row {
    Publication {
        activation: u64,
        version: u64,
        at_ms: i64,
    },
    Admission {
        instance: u64,
        route: u64,
    },
    Selection {
        instance: u64,
        route: u64,
        at_ms: i64,
    },
    Points {
        first: Point,
        count: u32,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Point {
    id: i32,
    key: PointKey,
    value: u16,
    revisions: RevisionPair,
    received_ns: i64,
    changed_ns: i64,
    config: u64,
    session: u64,
    predecessor: u64,
    state: u8,
}

impl Point {
    fn state(kind: SampleUpdateKind, freshness: Freshness) -> Option<u8> {
        match (kind, freshness) {
            (SampleUpdateKind::Observation, Freshness::Current) => Some(0),
            (SampleUpdateKind::Freshness | SampleUpdateKind::SourceGap, Freshness::Stale) => {
                Some(1)
            }
            (SampleUpdateKind::Freshness, Freshness::Recovering) => Some(2),
            _ => None,
        }
    }

    fn from_slot(view: SlotView<'_>, previous: Option<SlotView<'_>>) -> Option<Self> {
        let slot = view.slot;
        let SlotValue::UInt16(value) = slot.value else {
            return None;
        };
        if slot.origin_epochs.source_epoch.is_some() {
            return None;
        }
        Some(Self {
            id: view.meta.point_id,
            key: view.meta.key,
            value,
            revisions: slot.revisions,
            received_ns: slot.received_time?.timestamp_nanos_opt()?,
            changed_ns: slot.state_changed_at.timestamp_nanos_opt()?,
            config: slot.origin_epochs.config_epoch?.get(),
            session: slot.origin_epochs.session_epoch?.get(),
            predecessor: previous
                .filter(|old| {
                    old.meta.key == view.meta.key && old.slot.origin_epochs == slot.origin_epochs
                })
                .map_or(0, |old| old.slot.revisions.observation),
            state: Self::state(slot.flags.update_kind(), slot.flags.freshness())?,
        })
    }

    fn from_entry(entry: &CanonicalPointEntry, predecessor: u64) -> Option<Self> {
        let sample = &entry.sample;
        let Some(NGValue::UInt16(value)) = sample.value.as_ref() else {
            return None;
        };
        if sample.value_type != Some(DataType::UInt16)
            || sample.source_quality != SourceQuality::default()
            || sample.source_time.is_some()
            || sample.source_time_status != SourceTimeStatus::NotProvided
            || sample.time_quality.is_some()
            || sample.protocol_time.is_some()
            || sample.origin.source_epoch.is_some()
            || sample.origin.source_id.is_some()
            || sample
                .point_key
                .strip_prefix("p1-0-")?
                .parse::<u16>()
                .ok()?
                != *value
        {
            return None;
        }
        Some(Self {
            id: sample.point_id,
            key: entry.point_key,
            value: *value,
            revisions: RevisionPair {
                semantic: entry.token.semantic,
                observation: entry.token.observation,
            },
            received_ns: sample.received_time?.timestamp_nanos_opt()?,
            changed_ns: sample.state_changed_at.timestamp_nanos_opt()?,
            config: sample.origin.config_epoch?.get(),
            session: sample.origin.session_epoch?.get(),
            predecessor,
            state: Self::state(sample.update_kind, sample.freshness)?,
        })
    }

    /// Consecutive IDs, slots and register values may share exactly the same evidence.
    fn follows(self, first: Self, offset: u32) -> bool {
        let (Ok(id_offset), Ok(value_offset)) = (i32::try_from(offset), u16::try_from(offset))
        else {
            return false;
        };
        first.id.checked_add(id_offset) == Some(self.id)
            && first.key.slot.checked_add(offset) == Some(self.key.slot)
            && first.value.checked_add(value_offset) == Some(self.value)
            && first.key.generation == self.key.generation
            && first.revisions == self.revisions
            && first.received_ns == self.received_ns
            && first.changed_ns == self.changed_ns
            && first.config == self.config
            && first.session == self.session
            && first.predecessor == self.predecessor
            && first.state == self.state
    }
}

impl Records {
    /// Append the committed source under the same guard that spanned publication.
    pub(crate) fn published(
        &mut self,
        previous: &DefaultStateVersion,
        version: &DefaultStateVersion,
        offsets: &[(u32, u32)],
        at_ms: i64,
    ) {
        let points = offsets.iter().map(|&(device, offset)| {
            let meta = version.topology.device(device)?;
            let local = meta.point_range.start.checked_add(offset)?;
            Point::from_slot(version.slot_by_local(local)?, previous.slot_by_local(local))
        });
        self.add(
            Row::Publication {
                activation: version.topology.activation_generation.get(),
                version: version.version,
                at_ms,
            },
            points,
        );
    }

    fn push(&mut self, row: Row) {
        if self.rows.len() >= MAX_ROWS {
            self.failure = Some("bounded row arena exhausted");
        } else if self.failure.is_none() {
            self.rows.push(row);
        }
    }

    fn add(&mut self, header: Row, points: impl Iterator<Item = Option<Point>>) {
        if self.failure.is_some() {
            return;
        }
        self.push(header);
        for point in points {
            let Some(point) = point else {
                self.failure = Some("input differs from the registered UInt16 source and its time or quality evidence");
                return;
            };
            if let Some(Row::Points { first, count }) = self.rows.last_mut() {
                if point.follows(*first, *count) {
                    *count += 1;
                    continue;
                }
            }
            self.push(Row::Points {
                first: point,
                count: 1,
            });
            if self.failure.is_some() {
                return;
            }
        }
    }
}

impl MappingDeliveryTrace {
    pub(crate) fn active() -> Option<&'static Self> {
        CAPTURE
            .get_or_init(|| {
                let destination = PathBuf::from(env::var_os("NG_GATEWAY_MAPPING_DELIVERY_TRACE")?);
                let mut rows = Vec::new();
                let failure = rows
                    .try_reserve_exact(MAX_ROWS)
                    .err()
                    .map(|_| "row arena admission refused");
                Some(Self {
                    destination,
                    records: Mutex::new(Records { rows, failure }),
                })
            })
            .as_ref()
    }

    /// Serialize the source's atomic publication with observation of any subsequent sink admission.
    pub(crate) fn publication(&self) -> MutexGuard<'_, Records> {
        self.records.lock()
    }

    /// The ledger supplies only entries it actually installed, while still holding ownership.
    pub(crate) fn admitted<'a>(
        &self,
        instance: u64,
        route: u64,
        entries: impl Iterator<Item = (&'a CanonicalPointEntry, u64)>,
    ) {
        self.records.lock().add(
            Row::Admission { instance, route },
            entries.map(|(entry, predecessor)| Point::from_entry(entry, predecessor)),
        );
    }

    /// Capture the exact ordered immutable selection before it crosses the native boundary.
    pub(crate) fn selected(
        &self,
        instance: u64,
        route: u64,
        at_ms: i64,
        entries: &[Arc<CanonicalPointEntry>],
    ) {
        self.records.lock().add(
            Row::Selection {
                instance,
                route,
                at_ms,
            },
            entries.iter().map(|entry| Point::from_entry(entry, 0)),
        );
    }
}

/// Flush the original owner events after the Gateway has joined its source and delivery owners.
pub fn write() -> StdResult<()> {
    let Some(trace) = MappingDeliveryTrace::active() else {
        return Ok(());
    };
    let (rows, failure) = {
        let mut records = trace.records.lock();
        let failure = records.failure.replace("capture already retired");
        (take(&mut records.rows), failure)
    };
    if let Some(reason) = failure {
        return Err(IoError::other(format!(
            "mapped delivery witness failed after {} rows: {reason}",
            rows.len()
        )));
    }
    if rows.is_empty() {
        return Err(IoError::other(
            "mapped delivery witness has no owner events",
        ));
    }
    let mut output = BufWriter::new(File::create_new(&trace.destination)?);
    writeln!(
        output,
        "mapped-delivery-v1\t{}\t{}\t{}",
        rows.len(),
        rows.capacity(),
        size_of::<Row>()
    )?;
    for row in &rows {
        match row {
            Row::Publication {
                activation,
                version,
                at_ms,
            } => writeln!(output, "publish\t{activation}\t{version}\t{at_ms}")?,
            Row::Admission { instance, route } => writeln!(output, "admit\t{instance}\t{route}")?,
            Row::Selection {
                instance,
                route,
                at_ms,
            } => writeln!(output, "select\t{instance}\t{route}\t{at_ms}")?,
            Row::Points { first: p, count } => writeln!(
                output,
                "points\t{}\t{}\t{}\t{}\t{count}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                p.id,
                p.key.slot,
                p.key.generation,
                p.value,
                p.revisions.semantic,
                p.revisions.observation,
                p.received_ns,
                p.changed_ns,
                p.config,
                p.session,
                p.predecessor,
                p.state
            )?,
        }
    }
    output.flush()
}
