//! Shared immutable canonical sample batches constructed once from southward state
//! and fanned out to 1/4/16 subscribed sinks without per-sink sample cloning or
//! per-sink JSON sizing.

use crate::{
    commissioning::verification::output::Stamp,
    southward::state::snapshot::{DefaultStateVersion, SlotView},
};
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    key::{DeviceKey, PointKey, SnapshotScope},
    sample::{FeedbackBasis, Freshness, PointSample, SampleOrigin},
};
use ng_gateway_sdk::{
    delivery_view::{
        BorrowedAttributes, BorrowedMetadata, BorrowedTelemetry, DeliverySelection, DeliveryView,
        SampleSliceView, SampleSource,
    },
    ingress::IngressGeneration,
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    southward::types::ReportType,
};
use serde::Serialize;
use serde_json::Value;
#[cfg(test)]
use std::{collections::HashSet, num::NonZeroU32};
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::Arc,
};

/// Upper bound used when measuring single-sample canonical JSON size once at batch creation.
const MAX_CANONICAL_MEASURE_BYTES: usize = 64 * 1024 * 1024;

/// Immutable revision coordinate identifying one exact point state observation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RevisionToken {
    /// Source origin epochs (`config_epoch`, `session_epoch`, `source_epoch`).
    pub(crate) origin: SampleOrigin,
    /// Monotonic semantic revision incremented on value/quality/freshness change.
    pub(crate) semantic: u64,
    /// Monotonic observation revision (`0` when channel is `ReportType::Change`).
    pub(crate) observation: u64,
}

impl RevisionToken {
    /// Compare only origin and semantic revision (ignoring `ReportType::Always` observations).
    pub(crate) fn same_semantic_state(&self, other: &Self) -> bool {
        self.origin == other.origin && self.semantic == other.semantic
    }

    /// Canonical total order over `(origin epochs, semantic, observation)`.
    pub(crate) fn precedes(&self, other: &Self) -> bool {
        let this = (
            &self.origin.config_epoch,
            &self.origin.session_epoch,
            &self.origin.source_epoch,
        );
        let that = (
            &other.origin.config_epoch,
            &other.origin.session_epoch,
            &other.origin.source_epoch,
        );
        this < that
            || (this == that
                && (self.semantic, self.observation) < (other.semantic, other.observation))
    }
}

/// Frozen metadata belongs to the batch, not the first point selected for a send.
#[derive(Debug, PartialEq)]
pub(crate) struct BatchContext {
    pub(crate) last_loss_version: u64,
    pub(super) channel_name: Arc<str>,
    pub(super) device_type: Arc<str>,
    pub(super) metadata: HashMap<String, Value>,
}

impl BatchContext {
    fn source(&self) -> SampleSource<'_> {
        SampleSource {
            channel_name: &self.channel_name,
            device_type: &self.device_type,
        }
    }
}

/// Shared, immutable per-point canonical entry built once per dirty point and reused
/// by `Arc::clone` across every subscribed sink.
#[derive(Debug)]
pub(crate) struct CanonicalPointEntry {
    /// Actual observation identity, independent of the Change-mode deduplication token.
    pub(crate) witness: Option<Stamp>,
    /// Owning device database identifier.
    pub(crate) device_id: i32,
    /// Authoritative generational device handle.
    pub(crate) device_key: DeviceKey,
    /// Authoritative generational point handle.
    pub(crate) point_key: PointKey,
    /// Fixed point scope bound at configuration activation.
    pub(crate) scope: SnapshotScope,
    /// Authoritative revision coordinate for fencing and coalescing.
    pub(crate) token: RevisionToken,
    /// Immutable point sample (already carries `RetainedBacking` for long String/Binary).
    pub(crate) sample: PointSample,
    /// Immutable device name shared across the batch.
    pub(crate) device_name: Arc<str>,
    /// Device summary timestamp for the batch.
    pub(crate) timestamp: DateTime<Utc>,
    /// Optional telemetry metadata shared across entries in the same batch.
    pub(crate) context: Arc<BatchContext>,
    /// Deterministic fingerprint of `(device identity, channel name, metadata)` for O(1) group partitioning.
    pub(crate) context_fingerprint: u64,
    /// Exact empty envelope JSON overhead for this scope/device/metadata (computed once).
    pub(crate) envelope_overhead_bytes: usize,
    /// Exact encoded sample JSON byte length (computed once).
    pub(crate) sample_bytes: usize,
}

impl CanonicalPointEntry {
    /// Total single-point encoded envelope byte count (`envelope_overhead + sample`).
    pub(crate) fn encoded_bytes(&self) -> usize {
        self.envelope_overhead_bytes
            .saturating_add(self.sample_bytes)
    }

    /// Build a `NorthwardData` envelope containing `samples` using this entry's frozen context.
    #[cfg(test)]
    pub(crate) fn build_envelope(&self, samples: Vec<PointSample>) -> NorthwardData {
        envelope_for_scope(
            self.device_id,
            self.scope,
            self.device_name.as_ref(),
            self.timestamp,
            &self.context.metadata,
            samples,
        )
    }
}

/// Frozen destination selection. Only the index of shared entries is per attempt.
#[derive(Debug)]
pub(super) struct SelectedPoints {
    pub context: Arc<CanonicalPointEntry>,
    pub entries: Vec<Arc<CanonicalPointEntry>>,
}

impl DeliverySelection for SelectedPoints {
    fn sample(&self, index: usize) -> Option<&PointSample> {
        self.entries.get(index).map(|entry| &entry.sample)
    }

    fn view(&self) -> DeliveryView<'_> {
        let head = &self.context;
        let values = SampleSliceView::Selected {
            owner: self,
            len: self.entries.len(),
        };
        if head.scope == SnapshotScope::Telemetry {
            return DeliveryView::Telemetry(BorrowedTelemetry {
                device_id: head.device_id,
                device_name: &head.device_name,
                source: Some(head.context.source()),
                timestamp: head.timestamp,
                values,
                metadata: BorrowedMetadata::Map(&head.context.metadata),
            });
        }
        let mut groups = [SampleSliceView::Slice(&[]); 3];
        groups[head.scope.envelope_group()] = values;
        let [client_attributes, shared_attributes, server_attributes] = groups;
        DeliveryView::Attributes(BorrowedAttributes {
            device_id: head.device_id,
            device_name: &head.device_name,
            source: Some(head.context.source()),
            timestamp: head.timestamp,
            client_attributes,
            shared_attributes,
            server_attributes,
        })
    }
}

/// Source proof computed once when the shared batch is built.
#[derive(Debug, Default, Clone, Copy)]
enum CurrentSource {
    #[default]
    NoCurrent,
    Current(IngressGeneration),
    Mixed,
}

impl CurrentSource {
    fn observe(&mut self, sample: &PointSample) {
        if sample.freshness != Freshness::Current {
            return;
        }
        *self = match (sample.origin.config_epoch, sample.origin.session_epoch) {
            (Some(config_epoch), Some(session_epoch)) => {
                let next = IngressGeneration {
                    config_epoch,
                    session_epoch,
                };
                match *self {
                    Self::NoCurrent => Self::Current(next),
                    Self::Current(previous) if previous == next => Self::Current(next),
                    _ => Self::Mixed,
                }
            }
            _ => Self::Mixed,
        };
    }
}

/// Single immutable canonical sample batch constructed once from southward state
/// and shared across all subscribed northward sinks.
#[derive(Debug)]
pub(crate) struct CanonicalSampleBatch {
    /// Owning device database identifier.
    pub(crate) device_id: i32,
    /// Whether any sample in this batch carries `Freshness::Current`.
    current_source: CurrentSource,
    /// Shared per-point canonical entries with pre-computed exact sizes.
    pub(crate) entries: Box<[Arc<CanonicalPointEntry>]>,
    /// Pre-computed whole-batch serialized byte estimate across all scopes.
    pub(crate) batch_encoded_bytes: usize,
    /// Exact logical charge if the destination retains each point independently.
    pub(super) retained_bytes: usize,
    /// Count of distinct logical envelopes (1 for telemetry-only or attributes-only, 2 for both).
    #[cfg(ng_measurement)]
    pub(crate) envelope_count: usize,
}

impl CanonicalSampleBatch {
    pub(super) fn source_matches(&self, active: Option<IngressGeneration>) -> bool {
        match self.current_source {
            CurrentSource::NoCurrent => true,
            CurrentSource::Current(epoch) => Some(epoch) == active,
            CurrentSource::Mixed => false,
        }
    }

    /// Build a canonical batch directly from one immutable [`DefaultStateVersion`]
    /// for either a dirty offset slice (`Some`) or a full-device replay (`None`).
    pub(crate) fn from_state_version(
        version: &DefaultStateVersion,
        device_id: i32,
        report_type: ReportType,
        dirty_relative_offsets: Option<&[u32]>,
    ) -> Option<Arc<Self>> {
        let dev = version.topology.device_by_id(device_id)?;
        let summary = version.device_summary(dev.local_device_idx as usize)?;
        if !summary.has_data {
            return None;
        }

        let context = Arc::new(BatchContext {
            last_loss_version: summary.last_loss_version,
            channel_name: Arc::clone(&dev.channel_name),
            device_type: Arc::clone(&dev.device_type),
            metadata: HashMap::new(),
        });
        let context_fingerprint = compute_context_fingerprint(&dev.device_name, &context);
        let mut scope_overhead: [Option<usize>; 4] = [None; 4];
        let mut entries: Vec<Arc<CanonicalPointEntry>> = Vec::new();
        let mut current_source = CurrentSource::default();
        let mut has_telemetry = false;
        let mut has_attributes = false;
        let mut total_sample_bytes = 0usize;
        let mut retained_bytes = 0usize;

        let output = version.topology.output.load();
        let mut push_view = |view: SlotView<'_>| {
            let scope = view.slot.flags.scope();
            let rev = view.revision_for(report_type);
            if rev.revision == 0 {
                return;
            }
            let sample = view.to_point_sample();
            current_source.observe(&sample);
            match scope {
                SnapshotScope::Telemetry => has_telemetry = true,
                SnapshotScope::ClientAttribute
                | SnapshotScope::SharedAttribute
                | SnapshotScope::ServerAttribute => has_attributes = true,
            }
            let scope_idx = scope as usize;
            let overhead = match scope_overhead[scope_idx] {
                Some(bytes) => bytes,
                None => {
                    let env = envelope_for_scope(
                        dev.device_id,
                        scope,
                        dev.device_name.as_ref(),
                        summary.last_update,
                        &context.metadata,
                        Vec::new(),
                    );
                    let bytes =
                        measure_json_bytes(&env, MAX_CANONICAL_MEASURE_BYTES).unwrap_or(usize::MAX);
                    scope_overhead[scope_idx] = Some(bytes);
                    bytes
                }
            };
            let sample_bytes =
                measure_json_bytes(&sample, MAX_CANONICAL_MEASURE_BYTES).unwrap_or(usize::MAX);
            total_sample_bytes = total_sample_bytes.saturating_add(sample_bytes);
            retained_bytes = retained_bytes
                .saturating_add(sample_bytes)
                .saturating_add(overhead);
            entries.push(Arc::new(CanonicalPointEntry {
                witness: output
                    .as_ref()
                    .filter(|_| view.slot.qualifies(FeedbackBasis::SourceGood))
                    .and_then(|route| {
                        route.sample(
                            version.topology.activation_generation,
                            view.meta.point_id,
                            view.slot.last_channel_version,
                            view.slot.revisions.observation,
                        )
                    }),
                device_id: dev.device_id,
                device_key: dev.key,
                point_key: view.meta.key,
                scope,
                token: RevisionToken {
                    origin: sample.origin.clone(),
                    semantic: rev.revision,
                    observation: rev.observation_revision,
                },
                sample,
                device_name: Arc::clone(&dev.device_name),
                timestamp: summary.last_update,
                context: Arc::clone(&context),
                context_fingerprint,
                envelope_overhead_bytes: overhead,
                sample_bytes,
            }));
        };

        match dirty_relative_offsets {
            Some(offsets) => {
                for &rel in offsets {
                    let Some(local_slot) = dev.point_range.start.checked_add(rel) else {
                        continue;
                    };
                    if local_slot >= dev.point_range.end {
                        continue;
                    }
                    if let Some(view) = version.slot_by_local(local_slot) {
                        push_view(view);
                    }
                }
            }
            None => {
                version.for_each_device_slot(device_id, push_view);
            }
        }

        if entries.is_empty() {
            return None;
        }

        let envelope_count = usize::from(has_telemetry) + usize::from(has_attributes);
        let envelope_sum = scope_overhead
            .iter()
            .flatten()
            .copied()
            .fold(0usize, usize::saturating_add);
        let comma_overhead = entries.len().saturating_sub(envelope_count);
        let batch_encoded_bytes = envelope_sum
            .saturating_add(total_sample_bytes)
            .saturating_add(comma_overhead);

        Some(Arc::new(Self {
            device_id: dev.device_id,
            current_source,
            entries: entries.into_boxed_slice(),
            batch_encoded_bytes,
            retained_bytes,
            #[cfg(ng_measurement)]
            envelope_count,
        }))
    }

    /// Construct a canonical batch from explicit entries (used by unit and integration fixtures).
    #[cfg(test)]
    pub(crate) fn from_test_parts(
        device_id: i32,
        device_name: &str,
        timestamp: DateTime<Utc>,
        scope: SnapshotScope,
        metadata: HashMap<String, Value>,
        samples: Vec<(PointSample, u64, u64)>,
    ) -> Result<Arc<Self>, &'static str> {
        let device_name_arc: Arc<str> = Arc::from(device_name);
        let context = Arc::new(BatchContext {
            last_loss_version: 0,
            channel_name: Arc::from("test-channel"),
            device_type: Arc::from("meter"),
            metadata,
        });
        let context_fingerprint = compute_context_fingerprint(&device_name_arc, &context);
        let empty_env = envelope_for_scope(
            device_id,
            scope,
            device_name,
            timestamp,
            &context.metadata,
            Vec::new(),
        );
        let overhead = measure_json_bytes(&empty_env, MAX_CANONICAL_MEASURE_BYTES)
            .map_err(|_| "failed to measure envelope")?;
        let mut entries = Vec::with_capacity(samples.len());
        let mut current_source = CurrentSource::default();
        let mut total_sample_bytes = 0usize;
        let mut seen = HashSet::with_capacity(samples.len());
        for (sample, semantic, observation) in samples {
            if semantic == 0 || !seen.insert((scope, sample.point_id)) {
                return Err("snapshot has invalid or repeated revision identities");
            }
            current_source.observe(&sample);
            let sample_bytes = measure_json_bytes(&sample, MAX_CANONICAL_MEASURE_BYTES)
                .map_err(|_| "failed to measure sample")?;
            total_sample_bytes = total_sample_bytes.saturating_add(sample_bytes);
            entries.push(Arc::new(CanonicalPointEntry {
                witness: None,
                device_id,
                device_key: DeviceKey::new(
                    u32::try_from(device_id).map_err(|_| "invalid device")?,
                    NonZeroU32::MIN,
                ),
                point_key: PointKey::new(
                    u32::try_from(sample.point_id).map_err(|_| "invalid point")?,
                    u32::try_from(device_id)
                        .ok()
                        .and_then(|id| id.checked_mul(4))
                        .and_then(|id| id.checked_add(scope as u32 + 1))
                        .and_then(NonZeroU32::new)
                        .ok_or("invalid fixture incarnation")?,
                ),
                scope,
                token: RevisionToken {
                    origin: sample.origin.clone(),
                    semantic,
                    observation,
                },
                sample,
                device_name: Arc::clone(&device_name_arc),
                timestamp,
                context: Arc::clone(&context),
                context_fingerprint,
                envelope_overhead_bytes: overhead,
                sample_bytes,
            }));
        }
        let comma_overhead = entries.len().saturating_sub(1);
        let batch_encoded_bytes = overhead
            .saturating_add(total_sample_bytes)
            .saturating_add(comma_overhead);
        #[cfg(ng_measurement)]
        let envelope_count = usize::from(!entries.is_empty());
        Ok(Arc::new(Self {
            device_id,
            current_source,
            retained_bytes: overhead
                .saturating_mul(entries.len())
                .saturating_add(total_sample_bytes),
            entries: entries.into_boxed_slice(),
            batch_encoded_bytes,
            #[cfg(ng_measurement)]
            envelope_count,
        }))
    }
}

/// Compute a deterministic 64-bit fingerprint over `(device identity, channel name, sorted metadata)` for group keys.
fn compute_context_fingerprint(device_name: &str, context: &BatchContext) -> u64 {
    let metadata = &context.metadata;
    let mut hasher = DefaultHasher::new();
    context.channel_name.hash(&mut hasher);
    context.device_type.hash(&mut hasher);
    device_name.hash(&mut hasher);
    metadata.len().hash(&mut hasher);
    if !metadata.is_empty() {
        let mut keys: Vec<&str> = metadata.keys().map(String::as_str).collect();
        keys.sort_unstable();
        for key in keys {
            key.hash(&mut hasher);
            if let Some(value) = metadata.get(key) {
                value.to_string().hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

/// Construct a `NorthwardData` envelope for one fixed scope.
pub(crate) fn envelope_for_scope(
    device_id: i32,
    scope: SnapshotScope,
    device_name: &str,
    timestamp: DateTime<Utc>,
    metadata: &HashMap<String, Value>,
    samples: Vec<PointSample>,
) -> NorthwardData {
    if scope == SnapshotScope::Telemetry {
        NorthwardData::Telemetry(TelemetryData {
            device_id,
            device_name: device_name.to_owned(),
            timestamp,
            values: samples,
            metadata: metadata.clone(),
        })
    } else {
        let mut attributes = AttributeData {
            device_id,
            device_name: device_name.to_owned(),
            timestamp,
            client_attributes: Vec::new(),
            shared_attributes: Vec::new(),
            server_attributes: Vec::new(),
        };
        match scope {
            SnapshotScope::ClientAttribute => attributes.client_attributes = samples,
            SnapshotScope::SharedAttribute => attributes.shared_attributes = samples,
            SnapshotScope::ServerAttribute => attributes.server_attributes = samples,
            SnapshotScope::Telemetry => {}
        }
        NorthwardData::Attributes(attributes)
    }
}

/// Measure exact JSON-serialized byte length under a hard byte limit without allocating.
pub(crate) fn measure_json_bytes(value: &impl Serialize, limit: usize) -> StdResult<usize> {
    let mut counter = BoundedByteCounter { bytes: 0, limit };
    serde_json::to_writer(&mut counter, value)
        .map_err(|error| IoError::new(StdErrorKind::InvalidData, error.to_string()))?;
    Ok(counter.bytes)
}

struct BoundedByteCounter {
    bytes: usize,
    limit: usize,
}

impl Write for BoundedByteCounter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let new_size = self
            .bytes
            .checked_add(bytes.len())
            .filter(|size| *size <= self.limit)
            .ok_or_else(|| {
                IoError::new(
                    StdErrorKind::InvalidData,
                    "delivery payload exceeds byte limit",
                )
            })?;
        self.bytes = new_size;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
