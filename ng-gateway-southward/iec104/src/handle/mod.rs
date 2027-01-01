pub(crate) mod mapping;
use self::mapping::Mapping;
use super::{
    connection::Connection,
    types::{
        Iec104Action, Iec104Channel, Iec104Device, Iec104Parameter, Iec104Point, TimeInterpretation,
    },
};
use crate::{
    connection::{
        monitor::{Gap, Scope},
        ReceivedAsdu,
    },
    control,
    query::Target,
    session::Schedule,
    time::{source_instant, EncodeTime},
};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    commissioning::binding::ControlMode,
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    sample::{
        time::SourceTimeStatus, Freshness, PointSample, QualityValidity, RawQuality,
        SampleUpdateKind, SourceQuality, TimeQuality,
    },
    value::{data_type::DataType, NGValue, NGValueCastError},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        compiled::{CompiledProtocolPlan, EmptyProtocolPlan},
        plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    ingress::{IngressGeneration, SampleIngress},
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    southward::{
        codec::ValueCodec,
        commissioning::{ObservationScope, ReadExtension, Session as ObservationSession},
        supervised::SouthwardHandle,
        types::{AccessMode, DataPointType},
        validation::downcast_parameters,
        CollectItem, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::protocol::ReconnectHandle,
    transform::Transform,
};
use ng_proto_iec104::{
    asdu::{Address, Asdu, Cause, Identifier, Transmission, TypeId, VariableStructure},
    command::{
        CounterQualifier, Double, Error as CommandError, InterrogationQualifier,
        Message as CommandMessage, Object as CommandObject, OutputMode, Regulating,
        Request as CommandRequest, SetpointQualifier, Single, StepDirection, SwitchState,
        Value as CommandValue,
    },
    confirmation::Operation,
    information::{NormalizedValue, QualityDescriptor, QualityFlags},
    monitoring::{Error as MonitoringError, Message, Value},
    time::Source,
};
use parking_lot::RwLock;
use std::{
    collections::HashMap,
    mem,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};
use tracing::instrument;

/// A protocol owner and the exact host source generation installed with it.
pub(crate) struct LiveSession {
    pub(crate) protocol: Arc<Connection>,
    pub(crate) generation: IngressGeneration,
}

/// Only qualified mapped process data can establish source activity.
pub(crate) enum SourceActivity {
    Ignored,
    Observed,
    Expired,
}

/// IEC 60870-5-104 data-plane handle (published when Connected/Ready).
///
/// - Single TCP session per channel (remote station)
/// - Report-only collection model: publish incoming ASDUs through northbound pipeline
/// - Optional startup sequence: Counter/General Interrogation when Active
pub struct Iec104Handle {
    /// Config
    inner: Arc<Iec104Channel>,
    /// Publisher for northward data
    pub(crate) ingress: Arc<dyn SampleIngress>,
    /// Current active protocol session (present only when Connected/Ready).
    session: ArcSwapOption<LiveSession>,
    /// Best-effort reconnect request handle (set on each attempt).
    reconnect: ArcSwapOption<ReconnectHandle>,
    /// CA -> CaSnapshot (supports multiple devices per CA)
    mapping: RwLock<Arc<Mapping>>,
    /// Metrics
    total_requests: Arc<AtomicU64>,
    successful_requests: Arc<AtomicU64>,
    failed_requests: Arc<AtomicU64>,
    last_avg_response_time_ms: Arc<AtomicU64>,
}

// Point metadata with device information
#[derive(Debug, Clone, PartialEq)]
struct PointMeta {
    since: Option<Arc<OnceLock<Instant>>>,
    point_id: i32,
    device_id: i32,
    device_name: Arc<str>,
    /// Stable point key within the device.
    ///
    /// This is used to populate `PointSample.point_key` so northward plugins can avoid
    /// repeated `point_id -> PointMeta` lookups.
    point_key: Arc<str>,
    data_type: DataType,
    transform: Transform,
    /// Data point kind used to decide publishing channel
    kind: DataPointType,
}

impl PointMeta {
    /// Get the wire data type (protocol-level, memory-layout semantics).
    fn wire_data_type(&self) -> DataType {
        self.data_type
    }

    /// Get the logical data type (gateway-facing semantics).
    ///
    /// This is derived from `transform.transform_data_type` and falls back to the
    /// wire data type when not configured.
    fn logical_data_type(&self) -> DataType {
        self.transform
            .resolve_logical_datatype(self.wire_data_type())
    }
}

// Points retain the complete low24bit IOA and high8bit type identity.
type PointsMap = HashMap<u32, PointMeta>;

// Device values map: device_id -> (device_name, telemetry_values, attribute_values)
type DeviceValuesMap = HashMap<i32, (Arc<str>, Vec<PointSample>, Vec<PointSample>)>;

/// Diagnostic counters for a decoded ASDU.
#[derive(Debug, Default)]
struct ExtractStats {
    /// Number of information objects decoded from the ASDU payload.
    total_infos: usize,
    /// Number of information objects that matched a configured `(type_id, ioa)` point.
    matched_infos: usize,
    /// A bounded sample of unmatched IOAs for quick troubleshooting.
    unmatched_ioas: Vec<u32>,
}

fn push_unmatched_ioa(stats: &mut ExtractStats, ioa: Address) {
    let ioa = u32::from(ioa);
    if stats.unmatched_ioas.len() >= 8 || stats.unmatched_ioas.contains(&ioa) {
        return;
    }
    stats.unmatched_ioas.push(ioa);
}

#[derive(Clone, Copy)]
struct SampleTime {
    received_time: DateTime<Utc>,
    source: Option<Source>,
    interpretation: Option<TimeInterpretation>,
}
impl SampleTime {
    fn quality(self, absolute_time_present: bool) -> Option<TimeQuality> {
        let source = self.source?;
        let (fields_valid, summer_time, substituted, bytes, protocol, bit_len) = match source {
            Source::Partial(value) => (
                value.valid(),
                None,
                value.substituted(),
                Arc::<[u8]>::from(<[u8; 3]>::from(value)),
                "iec104.cp24time2a",
                24,
            ),
            Source::Full(value) => (
                value.fields_valid(),
                Some(value.fields().summer_time),
                value.fields().substituted,
                Arc::<[u8]>::from(<[u8; 7]>::from(value)),
                "iec104.cp56time2a",
                56,
            ),
        };
        Some(TimeQuality {
            validity: if !fields_valid {
                QualityValidity::Invalid
            } else if matches!(source, Source::Full(_)) {
                if self.interpretation.is_none()
                    || matches!(self.interpretation, Some(TimeInterpretation::Unknown {}))
                    || matches!((source, self.interpretation),
                    (Source::Full(value), Some(TimeInterpretation::Fixed {summer_offset_minutes:None,..})) if value.fields().summer_time)
                {
                    QualityValidity::Unknown
                } else if absolute_time_present {
                    QualityValidity::Good
                } else {
                    QualityValidity::Invalid
                }
            } else {
                QualityValidity::Good
            },
            clock_failure: None,
            clock_not_synchronized: None,
            leap_seconds_known: None,
            summer_time,
            substituted: Some(substituted),
            accuracy: None,
            raw: Some(RawQuality {
                protocol: Arc::from(protocol),
                bit_len,
                bytes,
            }),
        })
    }
}

/// Push a decoded point value into the per-device buffer, respecting `DataPointType`.
///
/// This helper eliminates the duplicated `PointSample` construction + match-on-kind
/// pattern across all IEC104 type branches.
fn push_point_value(
    per_device: &mut DeviceValuesMap,
    meta: &PointMeta,
    value: NGValue,
    time: SampleTime,
    source_quality: SourceQuality,
) {
    let entry = per_device.entry(meta.device_id).or_insert((
        Arc::clone(&meta.device_name),
        Vec::new(),
        Vec::new(),
    ));
    let source_time = time
        .source
        .and_then(|value| source_instant(value, time.interpretation));
    let mut pv = PointSample::observed(
        meta.point_id,
        Arc::clone(&meta.point_key),
        value,
        time.received_time,
    )
    .with_source_time(source_time);
    if source_time.is_none() {
        pv.source_time_status = match time.source {
            None => SourceTimeStatus::NotProvided,
            Some(Source::Partial(_)) => SourceTimeStatus::Partial,
            Some(Source::Full(value)) if !value.fields_valid() => SourceTimeStatus::Invalid,
            Some(Source::Full(_))
                if time.interpretation.is_none()
                    || matches!(time.interpretation, Some(TimeInterpretation::Unknown {})) =>
            {
                SourceTimeStatus::Uninterpreted
            }
            Some(Source::Full(value))
                if matches!(
                    time.interpretation,
                    Some(TimeInterpretation::Fixed {
                        summer_offset_minutes: None,
                        ..
                    })
                ) && value.fields().summer_time =>
            {
                SourceTimeStatus::Uninterpreted
            }
            Some(_) => SourceTimeStatus::Invalid,
        };
    }
    pv.time_quality = time.quality(source_time.is_some());
    pv.source_quality = source_quality;
    match meta.kind {
        DataPointType::Telemetry => entry.1.push(pv),
        DataPointType::Attribute => entry.2.push(pv),
    }
}

/// Preserve the descriptor exactly and normalize only explicitly parsed quality flags.
fn descriptor_quality(
    protocol: &'static str,
    invalid: bool,
    questionable: bool,
    raw: u8,
) -> SourceQuality {
    SourceQuality {
        test: None,
        validity: if invalid {
            QualityValidity::Invalid
        } else if questionable {
            QualityValidity::Questionable
        } else {
            QualityValidity::Good
        },
        raw: Some(RawQuality {
            protocol: Arc::from(protocol),
            bytes: Arc::from([raw]),
            bit_len: 8,
        }),
    }
}

fn qds_validity(quality: QualityDescriptor, transient: bool) -> QualityValidity {
    let flags = QualityFlags::from(u8::from(quality));
    if flags.invalid {
        QualityValidity::Invalid
    } else if flags.non_topical
        || flags.substituted
        || flags.blocked
        || quality.overflow()
        || transient
    {
        QualityValidity::Questionable
    } else {
        QualityValidity::Good
    }
}

fn qds_quality(quality: QualityDescriptor) -> SourceQuality {
    SourceQuality {
        validity: qds_validity(quality, false),
        raw: Some(RawQuality {
            protocol: Arc::from("iec104-qds"),
            bytes: Arc::from([u8::from(quality)]),
            bit_len: 8,
        }),
        test: None,
    }
}

/// Normalize supported monitoring values once for the live projection and the
/// engineering observer. SIQ and DIQ keep their state bits; BCR flags are not QDS.
pub(super) fn monitoring_quality(value: Value, transmission: Transmission) -> SourceQuality {
    let flags = |protocol, raw: u8| {
        let flags = QualityFlags::from(raw);
        descriptor_quality(
            protocol,
            flags.invalid,
            flags.non_topical || flags.substituted || flags.blocked,
            raw,
        )
    };
    let mut result = match value {
        Value::Single(point) => flags("iec104-siq", u8::from(point)),
        Value::Double(point) => flags("iec104-diq", u8::from(point)),
        Value::Step { position, quality } => SourceQuality {
            validity: qds_validity(quality, position.transient()),
            raw: Some(RawQuality {
                protocol: Arc::from("iec104-vti-qds"),
                bytes: Arc::from([u8::from(position), u8::from(quality)]),
                bit_len: 16,
            }),
            test: None,
        },
        Value::Bitstring { quality, .. }
        | Value::Scaled { quality, .. }
        | Value::ShortFloat { quality, .. }
        | Value::PackedStatus { quality, .. } => qds_quality(quality),
        Value::Normalized { quality, .. } => quality.map(qds_quality).unwrap_or_default(),
        Value::Integrated(counter) => descriptor_quality(
            "iec104-bcr",
            counter.invalid(),
            counter.adjusted(),
            counter.descriptor(),
        ),
        Value::ProtectionSingle { .. }
        | Value::ProtectionStart { .. }
        | Value::ProtectionOutput { .. } => SourceQuality::default(),
    };
    result.test = Some(transmission.test);
    if transmission.test && result.validity == QualityValidity::Good {
        result.validity = QualityValidity::Questionable;
    }
    result
}

#[derive(Debug, Default)]
pub(crate) struct CaSnapshot {
    points: PointsMap,
    /// Precompute bounded diagnostic samples once, outside the ASDU hot path.
    examples: HashMap<u8, Vec<u32>>,
}

impl CaSnapshot {
    fn insert(&mut self, key: u32, point: PointMeta) -> DriverResult<()> {
        self.points
            .try_reserve(1)
            .map_err(|_| DriverError::DataAdmission)?;
        if self.points.insert(key, point).is_some() {
            return Err(DriverError::ValidationError(
                "ambiguous IEC 104 monitoring address".into(),
            ));
        }
        let kind = (key >> 24) as u8;
        if !self.examples.contains_key(&kind) {
            self.examples
                .try_reserve(1)
                .map_err(|_| DriverError::DataAdmission)?;
        }
        let examples = self.examples.entry(kind).or_default();
        let ioa = key & u32::from(Address::MAX);
        let index = examples.partition_point(|&other| other < ioa);
        if index < 8 {
            if examples.len() == 8 {
                examples.pop();
            }
            examples
                .try_reserve(1)
                .map_err(|_| DriverError::DataAdmission)?;
            examples.insert(index, ioa);
        }
        Ok(())
    }
}

fn pack_key(ioa: Address, type_id: u8) -> u32 {
    (u32::from(type_id) << 24) | u32::from(ioa)
}

impl Iec104Handle {
    /// Create a new IEC104 handle (no I/O).
    ///
    /// # Notes
    /// - This is the data-plane handle published by the SDK `SupervisorLoop`.
    /// - The active protocol session is attached/detached by the supervised session lifecycle.
    pub fn new(
        inner: Arc<Iec104Channel>,
        ingress: Arc<dyn SampleIngress>,
        mapping: Mapping,
    ) -> Self {
        Self {
            inner,
            ingress,
            session: ArcSwapOption::from(None),
            reconnect: ArcSwapOption::from(None),
            mapping: RwLock::new(Arc::new(mapping)),
            last_avg_response_time_ms: Arc::new(AtomicU64::new(0)),
            total_requests: Arc::new(AtomicU64::new(0)),
            successful_requests: Arc::new(AtomicU64::new(0)),
            failed_requests: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Publish one protocol/generation pair without obtaining a later source fence.
    pub(crate) fn bind_session(
        &self,
        protocol: Arc<Connection>,
        generation: IngressGeneration,
    ) -> DriverResult<()> {
        if self.ingress.generation().ok() != Some(generation) {
            return Err(DriverError::ServiceUnavailable);
        }
        self.session.store(Some(Arc::new(LiveSession {
            protocol,
            generation,
        })));
        if self.ingress.generation().ok() != Some(generation) {
            self.unbind_session(generation);
            return Err(DriverError::ServiceUnavailable);
        }
        Ok(())
    }

    /// Old cleanup cannot clear a replacement association's published source.
    pub(crate) fn unbind_session(&self, generation: IngressGeneration) {
        self.session.rcu(|current| {
            if current
                .as_ref()
                .is_some_and(|live| live.generation == generation)
            {
                None
            } else {
                current.as_ref().map(Arc::clone)
            }
        });
    }

    /// Retain this exact native owner across an await and validate its source binding.
    pub(crate) async fn live_session(&self) -> DriverResult<Arc<LiveSession>> {
        let live = self
            .session
            .load_full()
            .ok_or(DriverError::ServiceUnavailable)?;
        if self.ingress.generation().ok() != Some(live.generation)
            || !live.protocol.is_active().await
        {
            return Err(DriverError::ServiceUnavailable);
        }
        Ok(live)
    }

    /// Set or clear the reconnect handle for this attempt.
    pub fn set_reconnect_handle(&self, h: Option<ReconnectHandle>) {
        self.reconnect.store(h.map(Arc::new));
    }

    /// Best-effort request to reconnect the current attempt.
    pub fn request_reconnect(&self, reason: impl Into<Arc<str>>) -> bool {
        self.reconnect
            .load()
            .as_ref()
            .map(|h| h.try_request_reconnect(reason))
            .unwrap_or(false)
    }

    /// Compile a deterministic, byte-bounded plan before opening a transport.
    pub(crate) fn interrogation_targets(&self) -> DriverResult<Vec<Target>> {
        let config = &self.inner.config;
        let general =
            config.auto_startup_general_interrogation || config.periodic_gi_interval_secs > 0;
        let counter =
            config.auto_startup_counter_interrogation || config.periodic_ci_interval_secs > 0;
        let count = self
            .mapping
            .read()
            .stations
            .len()
            .checked_mul(usize::from(general) + usize::from(counter))
            .ok_or_else(|| {
                DriverError::ConfigurationError("Interrogation target count overflow".into())
            })?;
        let per_target = Schedule::retained_bytes_per_target();
        if count > config.send_queue_capacity
            || count
                .checked_mul(per_target)
                .is_none_or(|bytes| bytes > config.max_pending_asdu_bytes)
        {
            return Err(DriverError::ConfigurationError(
                "Interrogation scheduling metadata exceeds the configured count/byte budget".into(),
            ));
        }
        let qoi = InterrogationQualifier::try_from(config.interrogation_qoi)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        let qcc = CounterQualifier::try_from(config.counter_group)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        let mut targets = Vec::new();
        targets
            .try_reserve_exact(count)
            .map_err(|error| DriverError::ResourceExhausted {
                resource: error.to_string(),
            })?;
        for ca in self.list_known_cas() {
            if counter {
                targets.push(Target::Counter { ca, qcc });
            }
            if general {
                targets.push(Target::General { ca, qoi });
            }
        }
        for &target in &targets {
            Asdu::try_from(target)?;
        }
        Ok(targets)
    }

    fn list_known_cas(&self) -> Vec<u16> {
        let mut cas = self
            .mapping
            .read()
            .stations
            .keys()
            .copied()
            .collect::<Vec<_>>();
        cas.sort_unstable();
        cas
    }

    /// Borrow validated protocol objects; value coercion and SDK projection stay in the adapter.
    fn extract_values_by_kind(
        points_map: &PointsMap,
        asdu: &Asdu,
        interpretation: Option<TimeInterpretation>,
        received_time: DateTime<Utc>,
        received_at: Instant,
    ) -> Result<(DeviceValuesMap, ExtractStats), MonitoringError> {
        let mut per_device = DeviceValuesMap::new();
        let mut stats = ExtractStats::default();
        let type_id = u8::from(asdu.identifier.type_id);
        let message = match Message::try_from((asdu.identifier, asdu.raw.as_ref())) {
            Ok(message) => message,
            // Commands/system responses have separate owners and are not telemetry.
            Err(MonitoringError::Type(_)) => return Ok((per_device, stats)),
            Err(error) => return Err(error),
        };
        for object in message {
            // These wire formats are decoded by the kernel but have no admitted point projection.
            if matches!(
                object.value,
                Value::ProtectionSingle { .. }
                    | Value::ProtectionStart { .. }
                    | Value::ProtectionOutput { .. }
                    | Value::PackedStatus { .. }
            ) {
                continue;
            }
            stats.total_infos += 1;
            let Some(meta) = points_map
                .get(&pack_key(object.address, type_id))
                .filter(|item| {
                    item.since
                        .as_ref()
                        .is_none_or(|stamp| stamp.get().is_some_and(|t| received_at >= *t))
                })
            else {
                push_unmatched_ioa(&mut stats, object.address);
                continue;
            };
            let raw = match object.value {
                Value::Single(point) => NGValue::Boolean(point.state()),
                Value::Double(point) => NGValue::UInt8(u8::from(point.state())),
                Value::Step { position, .. } => NGValue::Int8(position.position()),
                Value::Bitstring { bits, .. } => NGValue::UInt32(bits),
                Value::Normalized { value, .. } => NGValue::Float64(f64::from(value)),
                Value::Scaled { value, .. } => NGValue::Int16(value),
                Value::ShortFloat { bits, .. } => NGValue::Float32(f32::from_bits(bits)),
                Value::Integrated(counter) => NGValue::Int32(counter.value()),
                Value::ProtectionSingle { .. }
                | Value::ProtectionStart { .. }
                | Value::ProtectionOutput { .. }
                | Value::PackedStatus { .. } => continue,
            };
            let Some(value) =
                ValueCodec::project_scalar(&raw, meta.logical_data_type(), &meta.transform)
            else {
                continue;
            };
            push_point_value(
                &mut per_device,
                meta,
                value,
                SampleTime {
                    received_time,
                    source: object.time,
                    interpretation,
                },
                monitoring_quality(object.value, asdu.identifier.transmission),
            );
            stats.matched_infos += 1;
        }
        Ok((per_device, stats))
    }

    fn envelopes(per_device: DeviceValuesMap, now: DateTime<Utc>) -> Vec<NorthwardData> {
        let mut batch = Vec::new();
        for (device_id, (device_name, telemetry_values, attribute_values)) in per_device {
            if !telemetry_values.is_empty() {
                batch.push(NorthwardData::Telemetry(TelemetryData::new_with_ts(
                    device_id,
                    device_name.to_string(),
                    now,
                    telemetry_values,
                )));
            }

            if !attribute_values.is_empty() {
                batch.push(NorthwardData::Attributes(
                    AttributeData::new_client_attributes_with_ts(
                        device_id,
                        device_name.to_string(),
                        now,
                        attribute_values,
                    ),
                ));
            }
        }
        batch
    }

    /// Publish only the proven loss scope, in bounded chunks. This is an invalidation,
    /// never a replacement observation or a synthesized source-quality value.
    pub(crate) fn invalidate_gap(
        &self,
        generation: IngressGeneration,
        gap: Gap,
    ) -> DriverResult<()> {
        tracing::warn!(channel_id=self.inner.id,config_epoch=%generation.config_epoch,
            session_epoch=%generation.session_epoch, first_ordinal=gap.first,last_ordinal=gap.last,
            first_send=gap.first_send,last_send=gap.last_send,missing=gap.count(),scope=?gap.scope,
            "IEC104 monitoring gap");
        let mapping = self.mapping.read();
        let mut affected = DeviceValuesMap::new();
        let mut count = 0usize;
        let mut stage = |meta: &PointMeta| -> DriverResult<()> {
            if meta
                .since
                .as_ref()
                .is_some_and(|stamp| stamp.get().is_none_or(|time| *time > gap.received_at))
            {
                return Ok(());
            }
            let mut sample = PointSample::uninitialized(
                meta.point_id,
                Arc::clone(&meta.point_key),
                gap.received_time,
            );
            sample.update_kind = SampleUpdateKind::SourceGap;
            sample.freshness = Freshness::Stale;
            let entry = affected
                .entry(meta.device_id)
                .or_insert_with(|| (Arc::clone(&meta.device_name), Vec::new(), Vec::new()));
            match meta.kind {
                DataPointType::Telemetry => entry.1.push(sample),
                DataPointType::Attribute => entry.2.push(sample),
            }
            count += 1;
            if count == 128 {
                self.submit_gap(generation, mem::take(&mut affected), gap.received_time)?;
                count = 0;
            }
            Ok(())
        };
        match gap.scope {
            Scope::Point {
                station,
                address,
                type_id,
            } => {
                if let Some(meta) = mapping
                    .stations
                    .get(&station)
                    .and_then(|s| s.points.get(&pack_key(address, type_id)))
                {
                    stage(meta)?;
                }
            }
            Scope::Station(station) => {
                if let Some(snapshot) = mapping.stations.get(&station) {
                    for meta in snapshot.points.values() {
                        stage(meta)?;
                    }
                }
            }
            Scope::Association => {
                for snapshot in mapping.stations.values() {
                    for meta in snapshot.points.values() {
                        stage(meta)?;
                    }
                }
            }
        }
        if !affected.is_empty() {
            self.submit_gap(generation, affected, gap.received_time)?;
        }
        Ok(())
    }

    fn submit_gap(
        &self,
        generation: IngressGeneration,
        affected: DeviceValuesMap,
        when: DateTime<Utc>,
    ) -> DriverResult<()> {
        let batch = Self::envelopes(affected, when);
        self.ingress.accept(generation, &batch).map_err(|cause| {
            DriverError::InvalidStateError(format!("IEC104 gap could not be committed: {cause}"))
        })?;
        Ok(())
    }

    /// Process a single incoming ASDU and publish northward data.
    ///
    /// # Notes
    /// - This is part of the session `run()` receive loop (control-plane).
    /// - Publishing is best-effort; backpressure errors are accounted in metrics.
    pub fn process_asdu(
        &self,
        received: &ReceivedAsdu,
        generation: IngressGeneration,
        maximum_age: Option<Duration>,
    ) -> SourceActivity {
        let asdu = &received.asdu;
        let start_ts = Instant::now();
        let ca = asdu.identifier.common_address;
        let type_id = asdu.identifier.type_id as u8;
        let mapping = self.mapping.read();
        let Some(snapshot) = mapping.stations.get(&ca) else {
            tracing::warn!(
                channel_id = self.inner.id,
                ca,
                type_id,
                station_count = mapping.stations.len(),
                "IEC104 received ASDU for unknown common address"
            );
            return SourceActivity::Ignored;
        };
        let (per_device, stats) = match Self::extract_values_by_kind(
            &snapshot.points,
            asdu,
            self.inner.config.source_time,
            received.received_time,
            received.received_at,
        ) {
            Ok(values) => values,
            Err(error) => {
                tracing::warn!(channel_id = self.inner.id, ca, type_id, %error,
                    "IEC104 rejected an invalid monitoring payload");
                return SourceActivity::Ignored;
            }
        };

        if stats.total_infos > 0 {
            if stats.matched_infos == 0 {
                tracing::warn!(
                    channel_id = self.inner.id,
                    ca,
                    type_id,
                    total_infos = stats.total_infos,
                    unmatched_ioas = ?stats.unmatched_ioas,
                    configured_ioas=?snapshot.examples.get(&type_id),
                    configured_point_count = snapshot.points.len(),
                    "IEC104 ASDU decoded successfully but matched no configured points"
                );
            } else {
                tracing::debug!(
                    channel_id = self.inner.id,
                    ca,
                    type_id,
                    total_infos = stats.total_infos,
                    matched_infos = stats.matched_infos,
                    unmatched_ioas = ?stats.unmatched_ioas,
                    "IEC104 ASDU matched configured points"
                );
            }
        }

        if stats.matched_infos == 0 {
            return SourceActivity::Ignored;
        }
        if maximum_age.is_some_and(|limit| received.received_at.elapsed() >= limit) {
            return SourceActivity::Expired;
        }

        let now = received.received_time;
        let batch = Self::envelopes(per_device, now);
        if !batch.is_empty() {
            self.total_requests.fetch_add(1, Ordering::Relaxed);
            match self.ingress.accept(generation, &batch) {
                Ok(_) => {
                    self.successful_requests.fetch_add(1, Ordering::Relaxed);
                    let prev = self.last_avg_response_time_ms.load(Ordering::Acquire);
                    let elapsed_ms = start_ts.elapsed().as_millis() as u64;
                    let new_avg = if prev == 0 {
                        elapsed_ms
                    } else {
                        (prev.saturating_mul(9) + elapsed_ms) / 10
                    };
                    self.last_avg_response_time_ms
                        .store(new_avg, Ordering::Release);
                }
                Err(error) => {
                    self.failed_requests.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(channel_id = self.inner.id, envelopes = batch.len(), %error, "IEC104 ASDU admission rejected");
                }
            }
        }
        SourceActivity::Observed
    }
    /// Prepare the entire command before acquiring a durable send grant.
    fn prepare_command(
        &self,
        type_id: TypeId,
        ca: u16,
        ioa: Address,
        value: &NGValue,
        mode: ControlMode,
    ) -> DriverResult<Asdu> {
        if matches!(
            type_id,
            TypeId::C_SC_NA_1
                | TypeId::C_SC_TA_1
                | TypeId::C_DC_NA_1
                | TypeId::C_DC_TA_1
                | TypeId::C_RC_NA_1
                | TypeId::C_RC_TA_1
                | TypeId::C_SE_NA_1
                | TypeId::C_SE_TA_1
                | TypeId::C_SE_NB_1
                | TypeId::C_SE_TB_1
                | TypeId::C_SE_NC_1
                | TypeId::C_SE_TC_1
                | TypeId::C_BO_NA_1
                | TypeId::C_BO_TA_1
        ) && !value.data_type().is_numeric()
            && !(matches!(type_id, TypeId::C_SC_NA_1 | TypeId::C_SC_TA_1)
                && matches!(value, NGValue::Boolean(_)))
        {
            return Err(DriverError::ValidationError(
                "IEC104 process control requires numeric protocol units; Boolean is only valid for a single command".into(),
            ));
        }
        let cot = Transmission {
            test: false,
            negative: false,
            cause: Cause::Activation,
        };
        let time = if type_id.needs_time() {
            Some(
                EncodeTime {
                    instant: Utc::now(),
                    interpretation: self.inner.config.source_time.ok_or_else(|| {
                        DriverError::ConfigurationError(
                            "IEC104 timed control requires explicit source time interpretation"
                                .into(),
                        )
                    })?,
                }
                .encode()
                .map_err(|error| DriverError::ValidationError(error.to_string()))?,
            )
        } else {
            None
        };
        let cast = |error: NGValueCastError| DriverError::ValidationError(error.to_string());
        let fail = |error: CommandError| DriverError::ValidationError(error.to_string());
        let state = |field: &'static str| -> DriverResult<u8> {
            let numeric = f64::try_from(value).map_err(cast)?;
            match numeric {
                1.0 => Ok(1),
                2.0 => Ok(2),
                _ => Err(DriverError::ValidationError(format!(
                    "IEC104 {field} requires exact state1or2, without rounding or modulo reduction"
                ))),
            }
        };
        let native = match type_id {
            TypeId::C_SC_NA_1 | TypeId::C_SC_TA_1 => {
                let numeric = f64::try_from(value).map_err(cast)?;
                let state = match numeric {
                    0.0 => false,
                    1.0 => true,
                    _ => {
                        return Err(DriverError::ValidationError(
                            "IEC104 single command requires Boolean or exact numeric0or1".into(),
                        ))
                    }
                };
                CommandValue::Single(Single::new(state, false, OutputMode::DeviceDefault))
            }
            TypeId::C_DC_NA_1 | TypeId::C_DC_TA_1 => CommandValue::Double(Double::new(
                SwitchState::try_from(state("double command")?).map_err(fail)?,
                false,
                OutputMode::DeviceDefault,
            )),
            TypeId::C_RC_NA_1 | TypeId::C_RC_TA_1 => CommandValue::Regulating(Regulating::new(
                StepDirection::try_from(state("regulating command")?).map_err(fail)?,
                false,
                OutputMode::DeviceDefault,
            )),
            TypeId::C_SE_NA_1 | TypeId::C_SE_TA_1 => CommandValue::Normalized {
                value: NormalizedValue::try_from(f64::try_from(value).map_err(cast)?)
                    .map_err(|error| DriverError::ValidationError(error.to_string()))?,
                qualifier: SetpointQualifier::new(false, 0).map_err(fail)?,
            },
            TypeId::C_SE_NB_1 | TypeId::C_SE_TB_1 => CommandValue::Scaled {
                value: {
                    let numeric = f64::try_from(value).map_err(cast)?;
                    if numeric.fract() != 0.0
                        || !(f64::from(i16::MIN)..=f64::from(i16::MAX)).contains(&numeric)
                    {
                        return Err(DriverError::ValidationError(
                            "IEC104 scaled command requires an exact16bit signed integer".into(),
                        ));
                    }
                    numeric as i16
                },
                qualifier: SetpointQualifier::new(false, 0).map_err(fail)?,
            },
            TypeId::C_SE_NC_1 | TypeId::C_SE_TC_1 => CommandValue::ShortFloat {
                bits: f32::try_from(value).map_err(cast)?.to_bits(),
                qualifier: SetpointQualifier::new(false, 0).map_err(fail)?,
            },
            TypeId::C_BO_NA_1 | TypeId::C_BO_TA_1 => {
                let numeric = f64::try_from(value).map_err(cast)?;
                if !numeric.is_finite()
                    || numeric.fract() != 0.0
                    || !(0.0..=f64::from(u32::MAX)).contains(&numeric)
                {
                    return Err(DriverError::ValidationError(
                        "IEC104 bitstring requires an exact32bit unsigned pattern".into(),
                    ));
                }
                CommandValue::Bitstring(numeric as u32)
            }
            _ => {
                return Err(DriverError::ValidationError(
                    "unsupported IEC104 command type".into(),
                ))
            }
        };
        let message = CommandMessage::try_from((
            Identifier {
                type_id,
                variable: VariableStructure::try_from((false, 1))
                    .map_err(|error| DriverError::ValidationError(error.to_string()))?,
                transmission: cot,
                originator: 0,
                common_address: ca,
            },
            CommandObject {
                address: ioa,
                value: native,
                time,
            },
        ))
        .map_err(fail)?;
        let request = CommandRequest::try_from(message).map_err(fail)?;
        let request = if mode == ControlMode::SelectBeforeOperate {
            CommandRequest::try_from((request, Operation::Select))
                .map_err(|error| DriverError::ValidationError(error.to_string()))?
        } else {
            request
        };
        Asdu::try_from(request).map_err(|error| DriverError::ValidationError(error.to_string()))
    }

    /// Point ownership and protocol units are proved before the physical claim; Core owns inverse mapping.
    fn prepare_point_command(
        &self,
        device: &Iec104Device,
        point: &Iec104Point,
        value: &NGValue,
    ) -> DriverResult<Asdu> {
        if device.channel_id != self.inner.id
            || point.device_id != device.id
            || !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite)
        {
            return Err(DriverError::ValidationError(
                "IEC104 writable point does not belong to this channel/device".into(),
            ));
        }
        let target = point.write.ok_or_else(|| {
            DriverError::ValidationError("IEC104 command binding is missing".into())
        })?;
        let type_id = TypeId::try_from(target.type_id)
            .map_err(|_| DriverError::ValidationError("IEC104 command TypeID is invalid".into()))?;
        if device.ca == u16::MAX || device.ca == 0 {
            return Err(DriverError::ValidationError(
                "IEC104 command requires a unicast station".into(),
            ));
        }
        // Core owns the inverse mapping. Only the explicit command owns the send coordinates.
        self.prepare_command(type_id, device.ca, target.ioa, value, target.control_mode)
    }

    async fn dispatch_commands(
        &self,
        commands: Vec<Asdu>,
        context: ControlContext,
        phase: ControlSendPhase,
    ) -> DriverResult<ControlOutcome> {
        let session = self.live_session().await?;
        if session.generation != context.target().generation {
            return Err(DriverError::InvalidStateError(
                "IEC104 control refers to another protocol source generation".into(),
            ));
        }
        let actual =
            control::binding_for_commands(context.target().binding.authority_id, &commands)?;
        if !context.target().binding.covers(&actual) {
            return Err(DriverError::ValidationError(
                "IEC104 command footprint is outside the authorized physical binding".into(),
            ));
        }
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        let outcome = session
            .protocol
            .execute_control(commands, context, phase)
            .await;
        if matches!(&outcome, Ok(ControlOutcome::ProtocolSucceeded { .. })) {
            self.successful_requests.fetch_add(1, Ordering::Relaxed);
        } else {
            self.failed_requests.fetch_add(1, Ordering::Relaxed);
        }
        outcome
    }
}

#[async_trait]
impl SouthwardHandle for Iec104Handle {
    fn extend_reads(
        &self,
        extension: ReadExtension<'_>,
        publish: &mut dyn FnMut() -> DriverResult<()>,
    ) -> DriverResult<()> {
        self.install_mapping(extension, publish)
    }

    fn prepare_observation(
        &self,
        scope: ObservationScope,
    ) -> DriverResult<Arc<dyn ObservationSession>> {
        let live = self.session.load();
        let active = live
            .as_ref()
            .filter(|s| Some(s.generation) == self.ingress.generation().ok())
            .ok_or(DriverError::ServiceUnavailable)?;
        if scope.channel_id != self.inner.id
            || scope.device.as_ref().is_some_and(|ca| {
                ca.parse::<u16>()
                    .ok()
                    .is_none_or(|n| n == 0 || n == u16::MAX || n.to_string() != *ca)
            })
        {
            return Err(DriverError::ValidationError(
                "invalid observation station".into(),
            ));
        }
        active.protocol.observation.prepare(scope)
    }

    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        let commands = match request {
            ControlBindingRequest::Method { .. } => {
                return Err(DriverError::CapabilityNotSupported {
                    capability_id: "control.method".into(),
                })
            }
            ControlBindingRequest::Point {
                device,
                point,
                value,
            } => {
                let device = device.downcast_ref::<Iec104Device>().ok_or_else(|| {
                    DriverError::ConfigurationError("RuntimeDevice is not Iec104Device".into())
                })?;
                let point = point.downcast_ref::<Iec104Point>().ok_or_else(|| {
                    DriverError::ConfigurationError("RuntimePoint is not Iec104Point".into())
                })?;
                vec![self.prepare_point_command(device, point, value)?]
            }
            ControlBindingRequest::Action {
                device,
                action,
                parameters,
            } => {
                let device = device.downcast_ref::<Iec104Device>().ok_or_else(|| {
                    DriverError::ConfigurationError("RuntimeDevice is not Iec104Device".into())
                })?;
                let action = action.downcast_ref::<Iec104Action>().ok_or_else(|| {
                    DriverError::ConfigurationError("RuntimeAction is not Iec104Action".into())
                })?;
                if device.channel_id != self.inner.id || action.device_id != device.id {
                    return Err(DriverError::ValidationError(
                        "IEC104 action does not belong to this channel/device".into(),
                    ));
                }
                let mut commands = Vec::with_capacity(parameters.len());
                for (parameter, value) in parameters {
                    let parameter =
                        parameter.downcast_ref::<Iec104Parameter>().ok_or_else(|| {
                            DriverError::ConfigurationError(
                                "RuntimeParameter is not Iec104Parameter".into(),
                            )
                        })?;
                    let kind = TypeId::try_from(parameter.type_id).map_err(|_| {
                        DriverError::ValidationError("unknown IEC104 command type".into())
                    })?;
                    commands.push(self.prepare_command(
                        kind,
                        device.ca,
                        parameter.ioa,
                        value,
                        parameter.control_mode,
                    )?);
                }
                commands
            }
        };
        control::binding_for_commands(authority_id, &commands)
    }

    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        Some(SessionCapabilities::static_default())
    }

    fn compile_collection_plan(
        &self,
        _: &[CollectItem],
        _expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        Ok(EmptyProtocolPlan::try_new(plan_key, budget).ok_or(DriverError::DataAdmission)?)
    }

    #[instrument(level = "debug", skip_all)]
    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        plan.downcast_ref::<EmptyProtocolPlan>()
            .ok_or_else(|| {
                DriverError::ConfigurationError("Unexpected compiled IEC104 plan".into())
            })?
            .finish(context)
    }

    #[instrument(level = "debug", skip_all)]
    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        action.downcast_ref::<Iec104Action>().ok_or_else(|| {
            DriverError::ConfigurationError("RuntimeAction is not Iec104Action".into())
        })?;
        let device = device.downcast_ref::<Iec104Device>().ok_or_else(|| {
            DriverError::ConfigurationError("RuntimeDevice is not Iec104Device".into())
        })?;
        let parameters = downcast_parameters::<Iec104Parameter>(parameters)?;
        if parameters.is_empty() {
            return Err(DriverError::ValidationError(
                "IEC104 action has no commands".into(),
            ));
        }
        let mut commands = Vec::with_capacity(parameters.len());
        for (parameter, value) in &parameters {
            let type_id = TypeId::try_from(parameter.type_id)
                .map_err(|_| DriverError::ValidationError("unknown IEC104 command type".into()))?;
            commands.push(self.prepare_command(
                type_id,
                device.ca,
                parameter.ioa,
                value,
                parameter.control_mode,
            )?);
        }
        self.dispatch_commands(commands, context, ControlSendPhase::Action)
            .await
    }

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let device = device.downcast_ref::<Iec104Device>().ok_or_else(|| {
            DriverError::ConfigurationError("RuntimeDevice is not Iec104Device".into())
        })?;
        let point = point.downcast_ref::<Iec104Point>().ok_or_else(|| {
            DriverError::ConfigurationError("RuntimePoint is not Iec104Point".into())
        })?;
        let command = self.prepare_point_command(device, point, value)?;
        self.dispatch_commands(vec![command], context, ControlSendPhase::ParameterWrite)
            .await
    }
}

#[cfg(test)]
mod sample_quality_tests {
    use super::{
        descriptor_quality, pack_key, qds_quality, CaSnapshot, Iec104Handle, PointMeta, PointsMap,
    };
    use crate::types::TimeInterpretation;
    use bytes::Bytes;
    use chrono::{DateTime, Utc};
    use ng_gateway_models::{
        sample::QualityValidity,
        value::{data_type::DataType, NGValue},
    };
    use ng_gateway_sdk::{southward::types::DataPointType, transform::Transform};
    use ng_proto_iec104::{
        asdu::{Address, Asdu, Error as AsduError, TypeId, VariableStructure},
        information::{OutputCircuits, QualityDescriptor, QualityFlags, StartEvents},
        monitoring::Error as MonitoringError,
    };
    use std::{error::Error, sync::Arc, time::Instant};

    /// Independent protection masks cannot move into reserved bits.
    #[test]
    fn protection_masks_match_independent_original_assignments() -> Result<(), Box<dyn Error>> {
        let start = StartEvents::from(0x01);
        assert!(start.general(), "SPE general start belongs to bit0");
        let output = OutputCircuits::from(0x01);
        assert!(output.general(), "OCI general output belongs to bit0");
        Ok(())
    }

    /// Negative positions survive typed sample projection; transient never changes their sign.
    #[test]
    fn signed_step_position_projection_preserves_value_and_quality() -> Result<(), Box<dyn Error>> {
        let mut points = PointsMap::new();
        for type_id in [5, 6, 32] {
            points.insert(
                pack_key(Address::from([7, 0, 1]), type_id),
                PointMeta {
                    since: None,
                    point_id: 1,
                    device_id: 1,
                    device_name: Arc::from("device"),
                    point_key: Arc::from("position"),
                    data_type: DataType::Int8,
                    transform: Transform::default(),
                    kind: DataPointType::Telemetry,
                },
            );
        }
        for (octet, position, quality, validity) in [
            (0x3f, 63, 0, QualityValidity::Good),
            (0x40, -64, 0, QualityValidity::Good),
            (0x7f, -1, 0, QualityValidity::Good),
            (0xc0, -64, 0, QualityValidity::Questionable),
            (0xff, -1, 0, QualityValidity::Questionable),
            (0xff, -1, 0x80, QualityValidity::Invalid),
        ] {
            for (type_id, time) in [
                (5, &[][..]),
                (6, &[0xd2, 4, 18][..]),
                (32, &[0xd2, 4, 18, 3, 5, 6, 26][..]),
            ] {
                let mut wire = vec![type_id, 1, 3, 0, 1, 0, 7, 0, 1, octet, quality];
                wire.extend_from_slice(time);
                let asdu = Asdu::try_from(Bytes::from(wire))?;
                let (values, stats) = Iec104Handle::extract_values_by_kind(
                    &points,
                    &asdu,
                    None,
                    DateTime::from_timestamp(946684800, 123456789).ok_or("captured time absent")?,
                    Instant::now(),
                )?;
                assert_eq!(stats.matched_infos, 1);
                let sample = &values.get(&1).ok_or("step sample absent")?.1[0];
                assert_eq!(
                    sample.received_time,
                    DateTime::from_timestamp(946684800, 123456789)
                );
                // The unadmitted observation starts at reception; Core owns the publication clock.
                assert_eq!(
                    sample.state_changed_at,
                    sample.received_time.ok_or("receipt absent")?
                );
                assert_eq!(sample.value, Some(NGValue::Int8(position)));
                assert_eq!(sample.source_quality.validity, validity);
                assert_eq!(sample.source_quality.test, Some(false));
                assert_eq!(sample.source_time, None);
                assert_eq!(
                    sample
                        .source_quality
                        .raw
                        .as_ref()
                        .ok_or("VTI/QDS evidence absent")?
                        .bytes
                        .as_ref(),
                    &[octet, quality],
                );
            }
        }
        Ok(())
    }

    /// COT Test and raw invalid/source-clock facts cannot turn into ordinary current valid telemetry.
    #[test]
    fn source_time_projection_keeps_test_invalid_and_unknown_clock_facts(
    ) -> Result<(), Box<dyn Error>> {
        let mut points = PointsMap::new();
        points.insert(
            pack_key(Address::from([7, 0, 0]), 30),
            PointMeta {
                since: None,
                point_id: 1,
                device_id: 1,
                device_name: Arc::from("device"),
                point_key: Arc::from("point"),
                data_type: DataType::Boolean,
                transform: Transform::default(),
                kind: DataPointType::Telemetry,
            },
        );
        for (flags, interpretation, expected_time, expected_validity) in [
            (18, None, false, QualityValidity::Unknown),
            (
                18,
                Some(TimeInterpretation::Utc { century: 2000 }),
                true,
                QualityValidity::Good,
            ),
            (
                0x92,
                Some(TimeInterpretation::Utc { century: 2000 }),
                false,
                QualityValidity::Invalid,
            ),
        ] {
            let asdu = Asdu::try_from(Bytes::from(vec![
                30, 1, 0x83, 0, 1, 0, 7, 0, 0, 1, 0xd2, 4, flags, 3, 5, 6, 26,
            ]))?;
            let (values, stats) = Iec104Handle::extract_values_by_kind(
                &points,
                &asdu,
                interpretation,
                Utc::now(),
                Instant::now(),
            )?;
            assert_eq!(stats.matched_infos, 1);
            let sample = &values.get(&1).ok_or("sample absent")?.1[0];
            assert_eq!(sample.source_quality.test, Some(true));
            assert_eq!(
                sample.source_quality.validity,
                QualityValidity::Questionable
            );
            assert_eq!(sample.source_time.is_some(), expected_time);
            let time = sample
                .time_quality
                .as_ref()
                .ok_or("raw source time absent")?;
            assert_eq!(time.validity, expected_validity);
            assert_eq!(time.clock_failure, None);
            assert_eq!(time.clock_not_synchronized, None);
            assert_eq!(time.leap_seconds_known, None);
            assert_eq!(
                time.raw.as_ref().ok_or("raw bytes absent")?.bytes.as_ref(),
                &[0xd2, 4, flags, 3, 5, 6, 26]
            );
        }
        Ok(())
    }

    /// Real decoded telemetry cannot alias two wire addresses with identical low16bits.
    #[test]
    fn complete_address_projection_and_sq_crossing_preserve_sample_owners(
    ) -> Result<(), Box<dyn Error>> {
        for (bytes, addresses) in [
            (
                vec![1, 2, 3, 0, 1, 0, 7, 0, 0, 0, 7, 0, 1, 1],
                [7, 0x010007],
            ),
            (
                vec![1, 0x82, 3, 0, 1, 0, 0xff, 0xff, 0, 0, 1],
                [0xffff, 0x010000],
            ),
        ] {
            let mut points = PointsMap::new();
            for (index, address) in addresses.into_iter().enumerate() {
                points.insert(
                    pack_key(Address::try_from(address)?, u8::from(TypeId::M_SP_NA_1)),
                    PointMeta {
                        since: None,
                        point_id: i32::try_from(index + 1)?,
                        device_id: 1,
                        device_name: Arc::from("device"),
                        point_key: Arc::from(format!("point-{address}")),
                        data_type: DataType::Boolean,
                        transform: Transform::default(),
                        kind: DataPointType::Telemetry,
                    },
                );
            }
            let asdu = Asdu::try_from(Bytes::from(bytes))?;
            let (values, stats) = Iec104Handle::extract_values_by_kind(
                &points,
                &asdu,
                None,
                Utc::now(),
                Instant::now(),
            )?;
            assert_eq!(stats.total_infos, 2);
            assert_eq!(stats.matched_infos, 2);
            let (_, samples, attributes) = values.get(&1).ok_or("device samples absent")?;
            assert!(attributes.is_empty());
            assert_eq!(samples.len(), 2);
            assert_eq!(samples[0].point_id, 1);
            assert_eq!(samples[1].point_id, 2);
            assert_eq!(samples[0].value, Some(NGValue::Boolean(false)));
            assert_eq!(samples[1].value, Some(NGValue::Boolean(true)));
            let mut snapshot = CaSnapshot::default();
            for (key, point) in points {
                snapshot.insert(key, point)?;
            }
            assert_eq!(
                snapshot
                    .examples
                    .get(&1)
                    .ok_or("missing TypeID samples")?
                    .as_slice(),
                addresses
            );
        }
        let overflow = Asdu::try_from(Bytes::from_static(&[
            1, 0x82, 3, 0, 1, 0, 0xff, 0xff, 0xff, 0, 1,
        ]));
        assert!(matches!(overflow, Err(error) if error == AsduError::Address(0x01000000)));
        Ok(())
    }

    #[test]
    fn invalid_and_blocked_descriptors_preserve_all_wire_bits() {
        let invalid = qds_quality(QualityDescriptor::new(
            QualityFlags {
                invalid: true,
                non_topical: true,
                substituted: true,
                blocked: true,
            },
            true,
        ));
        assert_eq!(invalid.validity, QualityValidity::Invalid);
        assert_eq!(
            invalid.raw.as_ref().map(|raw| raw.bytes.as_ref()),
            Some(&[0xf1][..])
        );
        let blocked = descriptor_quality("iec104-siq", false, true, 0x11);
        assert_eq!(blocked.validity, QualityValidity::Questionable);
        assert_eq!(
            blocked.raw.as_ref().map(|raw| raw.bytes.as_ref()),
            Some(&[0x11][..])
        );
    }

    /// Missing QDS stays Unknown and a truncated second object cannot produce partial success.
    #[test]
    fn absent_quality_and_invalid_payload_do_not_claim_good_or_partial_success(
    ) -> Result<(), Box<dyn Error>> {
        let mut points = PointsMap::new();
        points.insert(
            pack_key(Address::from([7, 0, 1]), 21),
            PointMeta {
                since: None,
                point_id: 1,
                device_id: 1,
                device_name: Arc::from("device"),
                point_key: Arc::from("normalized"),
                data_type: DataType::Float64,
                transform: Transform::default(),
                kind: DataPointType::Telemetry,
            },
        );
        let asdu = Asdu::try_from(Bytes::from_static(&[21, 1, 3, 0, 1, 0, 7, 0, 1, 0, 0x80]))?;
        let (values, stats) =
            Iec104Handle::extract_values_by_kind(&points, &asdu, None, Utc::now(), Instant::now())?;
        assert_eq!(stats.matched_infos, 1);
        let sample = &values.get(&1).ok_or("normalized sample absent")?.1[0];
        assert_eq!(sample.value, Some(NGValue::Float64(-1.0)));
        assert_eq!(sample.source_quality.validity, QualityValidity::Unknown);
        assert_eq!(sample.source_quality.raw, None);
        let mut invalid = asdu;
        invalid.identifier.variable = VariableStructure::try_from((false, 2))?;
        invalid.raw = Bytes::from_static(&[7, 0, 1, 0, 0x80, 8, 0, 1, 0]);
        assert!(matches!(
            Iec104Handle::extract_values_by_kind(
                &points,
                &invalid,
                None,
                Utc::now(),
                Instant::now()
            ),
            Err(MonitoringError::Asdu(AsduError::Payload))
        ));
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/handle.rs"]
mod command_tests;

#[cfg(test)]
mod source_reception_tests {
    use super::{
        pack_key, CaSnapshot, Iec104Handle, Mapping, PointMeta, PointsMap, SourceActivity,
    };
    use crate::{
        connection::{
            monitor::{Gap, Scope},
            ReceivedAsdu,
        },
        types::Iec104Channel,
    };
    use bytes::Bytes;
    use chrono::{DateTime, Utc};
    use ng_gateway_models::{
        generation::{ConfigEpoch, SessionEpoch},
        sample::{Freshness, SampleUpdateKind},
        value::{data_type::DataType, NGValue},
    };
    use ng_gateway_sdk::{
        admission::ByteBudget,
        ingress::{
            IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch,
            SampleIngress, TimedIngressReceipt,
        },
        northward::{model::TelemetryData, NorthwardData},
        southward::{
            model::ConnectionPolicy,
            types::{CollectionType, DataPointType, ReportType, Status},
        },
        transform::Transform,
    };
    use ng_proto_iec104::asdu::{Address, Asdu};
    use std::{
        collections::HashMap,
        error::Error,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    const GENERATION: IngressGeneration = IngressGeneration {
        config_epoch: ConfigEpoch::initial(),
        session_epoch: SessionEpoch::from_raw(8).expect("nonzero test epoch"),
    };

    /// Observe the driver-to-host admission boundary with one bounded sample slot.
    /// The real host and browser gates independently verify authoritative Current state.
    #[derive(Debug, Default)]
    struct AdmissionProbe(Mutex<Option<(IngressGeneration, TelemetryData)>>);

    impl SampleIngress for AdmissionProbe {
        fn generation(&self) -> Result<IngressGeneration, IngressError> {
            Ok(GENERATION)
        }

        fn retire_generation(&self, _: IngressGeneration) -> Result<(), IngressError> {
            Err(IngressError::RetirementUnconfirmed)
        }

        fn accept(
            &self,
            generation: IngressGeneration,
            data: &[NorthwardData],
        ) -> Result<IngressReceipt, IngressError> {
            let [NorthwardData::Telemetry(data)] = data else {
                return Err(IngressError::UnsupportedEnvelope);
            };
            if data.values.len() != 1 {
                return Err(IngressError::UnsupportedEnvelope);
            }
            let mut slot = self.0.lock().map_err(|_| IngressError::Unavailable)?;
            if slot.is_some() {
                return Err(IngressError::BudgetExceeded {
                    scope: "test observation slot",
                    limit: 1,
                });
            }
            *slot = Some((generation, data.clone()));
            Ok(IngressReceipt {
                accepted_samples: 1,
                changed_samples: 1,
            })
        }

        fn accept_before(
            &self,
            _: IngressGeneration,
            _: &[NorthwardData],
            _: Instant,
        ) -> Result<TimedIngressReceipt, IngressError> {
            Err(IngressError::Unavailable)
        }

        fn accept_with_work(
            &self,
            generation: IngressGeneration,
            data: &[NorthwardData],
            deadline: Option<Instant>,
            _work: &mut IngressWork,
        ) -> Result<TimedIngressReceipt, IngressError> {
            // This observation double has no authoritative Core preparation workspace.
            match deadline {
                Some(deadline) => self.accept_before(generation, data, deadline),
                None => self
                    .accept(generation, data)
                    .map(|receipt| TimedIngressReceipt {
                        receipt,
                        admitted_no_later_than: Instant::now(),
                    }),
            }
        }

        fn accept_patches(
            &self,
            _: IngressGeneration,
            _: &[PointPatch],
        ) -> Result<IngressReceipt, IngressError> {
            Err(IngressError::UnsupportedEnvelope)
        }
    }

    /// System/unmapped/malformed traffic cannot renew process activity. A qualified
    /// but expired queued observation must never reach host latest-state admission;
    /// a fresh one retains its original receipt and captured producer generation.
    #[test]
    fn queued_source_age_and_activity_are_qualified_before_host_admission(
    ) -> Result<(), Box<dyn Error>> {
        let channel = Arc::new(Iec104Channel {
            id: 1,
            name: "source-reception".into(),
            driver_id: 1,
            collection_type: CollectionType::Report,
            report_type: ReportType::Change,
            period: None,
            status: Status::Enabled,
            connection_policy: ConnectionPolicy::default(),
            config: serde_json::from_value(serde_json::json!({"host":"127.0.0.1"}))?,
        });
        let mut points = PointsMap::new();
        points.insert(
            pack_key(Address::from([7, 0, 1]), 1),
            PointMeta {
                since: None,
                point_id: 1,
                device_id: 1,
                device_name: Arc::from("source"),
                point_key: Arc::from("pulse"),
                data_type: DataType::Boolean,
                transform: Transform::default(),
                kind: DataPointType::Telemetry,
            },
        );
        let mut sources = Mapping::build(&[], &HashMap::new(), &ByteBudget::try_new(65536)?)?;
        sources.stations.insert(
            1,
            CaSnapshot {
                points,
                ..CaSnapshot::default()
            },
        );
        let probe = Arc::new(AdmissionProbe::default());
        let handle = Iec104Handle::new(
            channel,
            Arc::clone(&probe) as Arc<dyn SampleIngress>,
            sources,
        );
        let received_time = DateTime::<Utc>::from_timestamp(946684800, 123456789)
            .ok_or("original wall-clock receipt absent")?;
        let maximum_age = Duration::from_secs(30);
        let stale = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .ok_or("original monotonic receipt absent")?;
        for wire in [
            vec![70, 1, 4, 0, 1, 0, 0, 0, 0, 0],
            vec![1, 1, 3, 0, 1, 0, 8, 0, 1, 1],
            vec![1, 1, 3, 0, 2, 0, 7, 0, 1, 1],
        ] {
            let received = ReceivedAsdu {
                asdu: Asdu::try_from(Bytes::from(wire))?,
                received_at: stale,
                received_time,
            };
            assert!(matches!(
                handle.process_asdu(&received, GENERATION, Some(maximum_age)),
                SourceActivity::Ignored
            ));
        }
        let asdu = Asdu::try_from(Bytes::from_static(&[1, 1, 3, 0, 1, 0, 7, 0, 1, 1]))?;
        // Deliberately damage an adapter payload after native construction to
        // verify that a faulty producer still cannot claim qualified activity.
        let malformed = ReceivedAsdu {
            asdu: Asdu {
                identifier: asdu.identifier,
                raw: Bytes::from_static(&[7, 0, 1]),
            },
            received_at: stale,
            received_time,
        };
        assert!(matches!(
            handle.process_asdu(&malformed, GENERATION, Some(maximum_age)),
            SourceActivity::Ignored
        ));
        let mut received = ReceivedAsdu {
            asdu,
            received_at: stale,
            received_time,
        };
        assert!(matches!(
            handle.process_asdu(&received, GENERATION, Some(maximum_age)),
            SourceActivity::Expired
        ));
        assert!(probe
            .0
            .lock()
            .map_err(|_| "observation probe poisoned")?
            .is_none());
        received.received_at = Instant::now();
        assert!(matches!(
            handle.process_asdu(&received, GENERATION, Some(maximum_age)),
            SourceActivity::Observed
        ));
        let (generation, admitted) = probe
            .0
            .lock()
            .map_err(|_| "observation probe poisoned")?
            .take()
            .ok_or("fresh source observation never reached host admission")?;
        assert_eq!(generation, GENERATION);
        assert_eq!(admitted.timestamp, received_time);
        let [sample] = admitted.values.as_slice() else {
            return Err("one mapped source sample required".into());
        };
        assert_eq!(sample.received_time, Some(received_time));
        assert_eq!(sample.value, Some(NGValue::Boolean(true)));
        assert_eq!(sample.point_id, 1);
        let gap = Gap {
            first: 1025,
            last: 1026,
            first_send: 1024,
            last_send: 1025,
            scope: Scope::Point {
                station: 1,
                address: Address::from([7, 0, 1]),
                type_id: 1,
            },
            received_at: Instant::now(),
            received_time: Utc::now(),
        };
        handle.invalidate_gap(GENERATION, gap)?;
        let (generation, lost) = probe
            .0
            .lock()
            .map_err(|_| "gap probe poisoned")?
            .take()
            .ok_or("gap was not delivered")?;
        assert_eq!(generation, GENERATION);
        let [lost] = lost.values.as_slice() else {
            return Err("one mapped gap required".into());
        };
        assert_eq!(lost.point_id, 1);
        assert_eq!(lost.value, None);
        assert_eq!(lost.freshness, Freshness::Stale);
        assert_eq!(lost.update_kind, SampleUpdateKind::SourceGap);
        let other = Gap {
            scope: Scope::Station(2),
            ..gap
        };
        handle.invalidate_gap(GENERATION, other)?;
        assert!(probe
            .0
            .lock()
            .map_err(|_| "unexpected admission")?
            .is_none());
        Ok(())
    }
}
