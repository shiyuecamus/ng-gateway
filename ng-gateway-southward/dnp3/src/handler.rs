use crate::{points::Points, types::Dnp3PointGroup, value_codec::Value};
use chrono::{DateTime, Utc};
use dnp3::{
    app::{
        measurement::{
            AnalogInput, AnalogOutputStatus, BinaryInput, BinaryOutputStatus, Counter, DoubleBit,
            DoubleBitBinaryInput, Flags, FrozenCounter, Time,
        },
        MaybeAsync, ResponseHeader,
    },
    master::{HeaderInfo, ReadHandler, ReadType, TaskError},
};
use ng_gateway_models::sample::{
    time::SourceTimeStatus, PointSample, QualityValidity, RawQuality, SourceQuality, TimeQuality,
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    ingress::{IngressGeneration, SampleIngress},
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    southward::types::DataPointType,
};

use std::{alloc::Layout, sync::Arc};

/// Parsed source evidence for one DNP3 measurement, with absent flags explicit.
struct Observation {
    group: Dnp3PointGroup,
    index: u16,
    flags: Option<Flags>,
    time: Option<Time>,
}

impl Observation {
    /// Stable protocol identity avoids allocating a temporary formatted name per alias.
    fn flags_protocol(&self) -> &'static str {
        match self.group {
            Dnp3PointGroup::BinaryInput => "dnp3/BinaryInput/flags",
            Dnp3PointGroup::DoubleBitBinaryInput => "dnp3/DoubleBitBinaryInput/flags",
            Dnp3PointGroup::BinaryOutput => "dnp3/BinaryOutput/flags",
            Dnp3PointGroup::Counter => "dnp3/Counter/flags",
            Dnp3PointGroup::FrozenCounter => "dnp3/FrozenCounter/flags",
            Dnp3PointGroup::AnalogInput => "dnp3/AnalogInput/flags",
            Dnp3PointGroup::AnalogOutput => "dnp3/AnalogOutput/flags",
            Dnp3PointGroup::OctetString => "dnp3/OctetString/flags",
        }
    }

    /// Account for the owned Arc payload and reference counts of raw quality evidence.
    fn maximum_heap_bytes(&self) -> Option<usize> {
        let mut bytes = 0_usize;
        for (present, protocol, payload) in [
            (self.flags.is_some(), self.flags_protocol(), 1),
            (self.time.is_some(), "dnp3/time48le", 6),
        ] {
            if present {
                for length in [protocol.len(), payload] {
                    let layout = Layout::new::<[usize; 2]>()
                        .extend(Layout::array::<u8>(length).ok()?)
                        .ok()?
                        .0
                        .pad_to_align();
                    bytes = bytes.checked_add(layout.size())?;
                }
            }
        }
        Some(bytes)
    }

    fn apply(&self, sample: &mut PointSample) {
        sample.source_time = self
            .time
            .and_then(|time| time.timestamp().to_datetime_utc());
        sample.source_time_status = if sample.source_time.is_some() {
            SourceTimeStatus::Provided
        } else if self.time.is_some() {
            SourceTimeStatus::Invalid
        } else {
            SourceTimeStatus::NotProvided
        };
        sample.time_quality = self.time.map(|time| TimeQuality {
            validity: if sample.source_time.is_none() {
                QualityValidity::Invalid
            } else if time.is_synchronized() {
                QualityValidity::Good
            } else {
                QualityValidity::Questionable
            },
            summer_time: None,
            substituted: None,
            clock_failure: Some(sample.source_time.is_none()),
            clock_not_synchronized: Some(!time.is_synchronized()),
            leap_seconds_known: None,
            accuracy: None,
            raw: Some(RawQuality {
                protocol: Arc::from("dnp3/time48le"),
                bytes: Arc::from(&time.timestamp().raw_value().to_le_bytes()[..6]),
                bit_len: 48,
            }),
        });
        let Some(flags) = self.flags else {
            return;
        };
        let common_details = flags.is_set(Flags::RESTART)
            || flags.is_set(Flags::REMOTE_FORCED)
            || flags.is_set(Flags::LOCAL_FORCED);
        let type_details = match self.group {
            Dnp3PointGroup::AnalogInput | Dnp3PointGroup::AnalogOutput => {
                flags.is_set(Flags::OVER_RANGE) || flags.is_set(Flags::REFERENCE_ERR)
            }
            Dnp3PointGroup::Counter | Dnp3PointGroup::FrozenCounter => {
                flags.is_set(Flags::ROLL_OVER) || flags.is_set(Flags::DISCONTINUITY)
            }
            Dnp3PointGroup::BinaryInput | Dnp3PointGroup::DoubleBitBinaryInput => {
                flags.is_set(Flags::CHATTER_FILTER)
            }
            _ => false,
        };
        let validity = if !flags.is_set(Flags::ONLINE) || flags.is_set(Flags::COMM_LOST) {
            QualityValidity::Invalid
        } else if common_details || type_details {
            QualityValidity::Questionable
        } else {
            QualityValidity::Good
        };
        sample.source_quality = SourceQuality {
            test: None,
            validity,
            raw: Some(RawQuality {
                protocol: Arc::from(self.flags_protocol()),
                bytes: Arc::from([flags.value]),
                bit_len: 8,
            }),
        };
    }
}

/// Bounded complete-fragment admission from one immutable native association generation.
pub(crate) struct Dnp3SoeHandler {
    points: Arc<Points>,
    ingress: Arc<dyn SampleIngress>,
    staging: ByteBudget,
    generation: IngressGeneration,
    object_limit: usize,
    byte_limit: usize,
    fragment: Option<Fragment>,
}

/// One active fragment owns every temporary allocation until its complete disposition.
struct Fragment {
    received: DateTime<Utc>,
    objects: usize,
    failure: bool,
    positions: Vec<Option<Position>>,
    group_positions: Vec<Option<usize>>,
    batch: Vec<NorthwardData>,
    memory: FragmentMemory,
    // Staged allocations must be destroyed before their shared byte credit.
    _lease: ByteLease,
}

/// One point's current position and live variable backing, replaced atomically in its envelope.
#[derive(Clone, Copy)]
struct Position {
    index: usize,
    heap_bytes: usize,
}

/// Requested heap layouts admitted inside the already reserved complete-fragment credit.
struct FragmentMemory {
    bytes: usize,
    limit: usize,
}

impl FragmentMemory {
    /// Reject the next allocation before it can exceed this fragment's byte allowance.
    fn charge(&mut self, bytes: usize) -> bool {
        let Some(next) = self
            .bytes
            .checked_add(bytes)
            .filter(|next| *next <= self.limit)
        else {
            return false;
        };
        self.bytes = next;
        true
    }

    /// Grow only after admitting simultaneous old/new storage; never use implicit Vec growth.
    fn reserve<T>(&mut self, values: &mut Vec<T>, required: usize, maximum: usize) -> bool {
        if required <= values.capacity() {
            return true;
        }
        if required > maximum {
            return false;
        }
        let Some(capacity) = required
            .checked_next_power_of_two()
            .map(|next| next.min(maximum))
        else {
            return false;
        };
        let Ok(layout) = Layout::array::<T>(capacity) else {
            return false;
        };
        if !self.charge(layout.size()) {
            return false;
        }
        let old_bytes = values.capacity() * std::mem::size_of::<T>();
        if values.try_reserve_exact(capacity - values.len()).is_err() {
            self.bytes -= layout.size();
            return false;
        }
        // The supported Rust Global allocator records exactly the requested RawVec capacity.
        // Fail closed if that supported-toolchain contract changes; allocator RSS is separate.
        if values.capacity() != capacity {
            return false;
        }
        self.bytes -= old_bytes;
        true
    }
}

impl Fragment {
    /// Allocate only dense topology indices before processing native observations.
    fn new(received: DateTime<Utc>, lease: ByteLease, points: &Points) -> Option<Self> {
        let limit = lease.bytes();
        let mut fragment = Self {
            received,
            objects: 0,
            failure: false,
            positions: Vec::new(),
            group_positions: Vec::new(),
            batch: Vec::new(),
            memory: FragmentMemory { bytes: 0, limit },
            _lease: lease,
        };
        if !fragment.memory.reserve(
            &mut fragment.positions,
            points.projection_count(),
            points.projection_count(),
        ) || !fragment.memory.reserve(
            &mut fragment.group_positions,
            points.groups().len(),
            points.groups().len(),
        ) {
            return None;
        }
        fragment.positions.resize(points.projection_count(), None);
        fragment.group_positions.resize(points.groups().len(), None);
        Some(fragment)
    }
}
impl Dnp3SoeHandler {
    /// Bind the host staging owner, original generation and exact local fragment limits.
    pub fn new(
        points: Arc<Points>,
        ingress: Arc<dyn SampleIngress>,
        generation: IngressGeneration,
        staging: ByteBudget,
        object_limit: usize,
        byte_limit: usize,
    ) -> Self {
        Self {
            points,
            ingress,
            generation,
            staging,
            object_limit,
            byte_limit,
            fragment: None,
        }
    }
    fn buffer(&mut self, observation: Observation, value: Value<'_>) {
        let Some(fragment) = &mut self.fragment else {
            return;
        };
        if fragment.failure {
            return;
        }
        if fragment.objects >= self.object_limit {
            fragment.failure = true;
            return;
        }
        fragment.objects += 1;
        let Some(heap_bytes) = observation
            .maximum_heap_bytes()
            .and_then(|quality| quality.checked_add(value.maximum_heap_bytes()))
        else {
            fragment.failure = true;
            return;
        };
        for projection in self
            .points
            .projections(observation.group, observation.index)
        {
            let group = &self.points.groups()[projection.group];
            let group_position = match fragment.group_positions[projection.group] {
                Some(position) => position,
                None => {
                    let required = fragment.batch.len() + 1;
                    if !fragment.memory.reserve(
                        &mut fragment.batch,
                        required,
                        self.points.groups().len(),
                    ) || !fragment.memory.charge(group.name.len())
                    {
                        fragment.failure = true;
                        return;
                    }
                    let device_name = group.name.to_string();
                    let envelope = match group.kind {
                        DataPointType::Telemetry => {
                            NorthwardData::Telemetry(TelemetryData::new_with_ts(
                                group.device_id,
                                device_name,
                                fragment.received,
                                Vec::new(),
                            ))
                        }
                        DataPointType::Attribute => {
                            NorthwardData::Attributes(AttributeData::new_client_attributes_with_ts(
                                group.device_id,
                                device_name,
                                fragment.received,
                                Vec::new(),
                            ))
                        }
                    };
                    let position = fragment.batch.len();
                    fragment.batch.push(envelope);
                    fragment.group_positions[projection.group] = Some(position);
                    position
                }
            };
            let values = match &mut fragment.batch[group_position] {
                NorthwardData::Telemetry(data) => &mut data.values,
                NorthwardData::Attributes(data) => &mut data.client_attributes,
                _ => {
                    fragment.failure = true;
                    return;
                }
            };
            let additional = projection
                .points
                .iter()
                .filter(|meta| fragment.positions[meta.slot].is_none())
                .count();
            let required = values.len() + additional;
            if !fragment.memory.reserve(values, required, group.samples) {
                fragment.failure = true;
                return;
            }
            for meta in &projection.points {
                if !fragment.memory.charge(heap_bytes) {
                    fragment.failure = true;
                    return;
                }
                let position = fragment.positions[meta.slot];
                let value = match value.project(meta) {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::warn!(point_id=meta.point_id, %error, "DNP3 complete fragment projection failed");
                        fragment.failure = true;
                        return;
                    }
                };
                let mut sample = PointSample::observed(
                    meta.point_id,
                    Arc::clone(&meta.key),
                    value,
                    fragment.received,
                );
                observation.apply(&mut sample);
                if let Some(position) = position {
                    values[position.index] = sample;
                    fragment.memory.bytes -= position.heap_bytes;
                    fragment.positions[meta.slot] = Some(Position {
                        index: position.index,
                        heap_bytes,
                    });
                } else {
                    fragment.positions[meta.slot] = Some(Position {
                        index: values.len(),
                        heap_bytes,
                    });
                    values.push(sample);
                }
            }
        }
    }
}

impl ReadHandler for Dnp3SoeHandler {
    fn begin_fragment(&mut self, _: ReadType, _: ResponseHeader) -> MaybeAsync<()> {
        // Retire any abandoned candidate before attempting the next reservation.
        self.fragment = None;
        let received = Utc::now();
        self.fragment = self
            .staging
            .reserve(self.byte_limit)
            .and_then(|lease| Fragment::new(received, lease, &self.points));
        MaybeAsync::ready(())
    }

    fn end_fragment(
        &mut self,
        _: ReadType,
        _: ResponseHeader,
        context: Option<&dnp3::master::ReadContext>,
    ) -> MaybeAsync<Result<(), TaskError>> {
        let Some(fragment) = self.fragment.take() else {
            return MaybeAsync::ready(Err(TaskError::ReadAdmissionRejected));
        };
        if let Some(error) = context.and_then(|context| context.check().err()) {
            return MaybeAsync::ready(Err(error));
        }
        if fragment.failure {
            return MaybeAsync::ready(Err(TaskError::ReadAdmissionRejected));
        }
        if !fragment.batch.is_empty() {
            let accepted = match context {
                Some(context) => self
                    .ingress
                    .accept_before(self.generation, &fragment.batch, context.deadline())
                    .map(|timed| timed.receipt),
                None => self.ingress.accept(self.generation, &fragment.batch),
            };
            if let Err(error) = accepted {
                tracing::warn!(envelopes = fragment.batch.len(), %error, "DNP3 latest-state fragment admission rejected");
                return MaybeAsync::ready(Err(TaskError::ReadAdmissionRejected));
            }
        }
        drop(fragment);
        MaybeAsync::ready(Ok(()))
    }

    fn handle_binary_input(
        &mut self,
        info: HeaderInfo,
        iter: &mut dyn Iterator<Item = (BinaryInput, u16)>,
    ) {
        for (value, index) in iter {
            self.buffer(
                Observation {
                    group: Dnp3PointGroup::BinaryInput,
                    index,
                    flags: info.has_flags.then_some(value.flags),
                    time: value.time,
                },
                Value::Binary(value.value),
            );
        }
    }

    fn handle_double_bit_binary_input(
        &mut self,
        info: HeaderInfo,
        iter: &mut dyn Iterator<Item = (DoubleBitBinaryInput, u16)>,
    ) {
        for (value, index) in iter {
            let v = match value.value {
                DoubleBit::Intermediate => 0,
                DoubleBit::DeterminedOff => 1,
                DoubleBit::DeterminedOn => 2,
                DoubleBit::Indeterminate => 3,
            };
            self.buffer(
                Observation {
                    group: Dnp3PointGroup::DoubleBitBinaryInput,
                    index,
                    flags: info.has_flags.then_some(value.flags),
                    time: value.time,
                },
                Value::Unsigned(v as u64),
            );
        }
    }

    fn handle_binary_output_status(
        &mut self,
        info: HeaderInfo,
        iter: &mut dyn Iterator<Item = (BinaryOutputStatus, u16)>,
    ) {
        for (value, index) in iter {
            self.buffer(
                Observation {
                    group: Dnp3PointGroup::BinaryOutput,
                    index,
                    flags: info.has_flags.then_some(value.flags),
                    time: value.time,
                },
                Value::Binary(value.value),
            );
        }
    }

    fn handle_counter(&mut self, info: HeaderInfo, iter: &mut dyn Iterator<Item = (Counter, u16)>) {
        for (value, index) in iter {
            self.buffer(
                Observation {
                    group: Dnp3PointGroup::Counter,
                    index,
                    flags: info.has_flags.then_some(value.flags),
                    time: value.time,
                },
                Value::Unsigned(value.value as u64),
            );
        }
    }

    fn handle_frozen_counter(
        &mut self,
        info: HeaderInfo,
        iter: &mut dyn Iterator<Item = (FrozenCounter, u16)>,
    ) {
        for (value, index) in iter {
            self.buffer(
                Observation {
                    group: Dnp3PointGroup::FrozenCounter,
                    index,
                    flags: info.has_flags.then_some(value.flags),
                    time: value.time,
                },
                Value::Unsigned(value.value as u64),
            );
        }
    }

    fn handle_analog_input(
        &mut self,
        info: HeaderInfo,
        iter: &mut dyn Iterator<Item = (AnalogInput, u16)>,
    ) {
        for (value, index) in iter {
            self.buffer(
                Observation {
                    group: Dnp3PointGroup::AnalogInput,
                    index,
                    flags: info.has_flags.then_some(value.flags),
                    time: value.time,
                },
                Value::Analog(value.value),
            );
        }
    }

    fn handle_analog_output_status(
        &mut self,
        info: HeaderInfo,
        iter: &mut dyn Iterator<Item = (AnalogOutputStatus, u16)>,
    ) {
        for (value, index) in iter {
            self.buffer(
                Observation {
                    group: Dnp3PointGroup::AnalogOutput,
                    index,
                    flags: info.has_flags.then_some(value.flags),
                    time: value.time,
                },
                Value::Analog(value.value),
            );
        }
    }

    fn handle_octet_string<'a>(
        &mut self,
        _: HeaderInfo,
        iter: &'a mut dyn Iterator<Item = (&'a [u8], u16)>,
    ) {
        for (value, index) in iter {
            self.buffer(
                Observation {
                    group: Dnp3PointGroup::OctetString,
                    index,
                    flags: None,
                    time: None,
                },
                Value::Octets(value),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Observation, Value};
    use crate::{report_tests::Fixture, types::Dnp3PointGroup};
    use bytes::Bytes;
    use chrono::Utc;
    use dnp3::{
        app::measurement::{Flags, Time},
        master::{ReadHandler, ReadType},
    };
    use ng_gateway_models::{
        sample::{PointSample, QualityValidity},
        value::{data_type::DataType, NGValue},
    };
    use ng_gateway_sdk::{
        admission::ByteBudget,
        ingress::{
            IngressError, IngressGeneration, IngressReceipt, PointPatch, SampleIngress,
            TimedIngressReceipt,
        },
        northward::{model::TelemetryData, NorthwardData},
    };

    use std::{
        error::Error,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    struct ObservedBytes {
        value: Box<[u8]>,
        budget: ByteBudget,
        observed_charge: Arc<AtomicUsize>,
    }

    impl AsRef<[u8]> for ObservedBytes {
        fn as_ref(&self) -> &[u8] {
            &self.value
        }
    }

    impl Drop for ObservedBytes {
        fn drop(&mut self) {
            self.observed_charge
                .store(self.budget.used_bytes(), Ordering::SeqCst);
        }
    }

    #[derive(Debug)]
    struct DeduplicatingIngress;

    impl SampleIngress for DeduplicatingIngress {
        fn generation(&self) -> Result<IngressGeneration, IngressError> {
            Ok(IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            })
        }
        fn retire_generation(&self, _: IngressGeneration) -> Result<(), IngressError> {
            Err(IngressError::RetirementUnconfirmed)
        }
        fn accept(
            &self,
            _: IngressGeneration,
            data: &[NorthwardData],
        ) -> Result<IngressReceipt, IngressError> {
            let [NorthwardData::Telemetry(envelope)] = data else {
                return Err(IngressError::UnsupportedEnvelope);
            };
            let [sample] = envelope.values.as_slice() else {
                return Err(IngressError::UnsupportedEnvelope);
            };
            let Some(NGValue::Binary(value)) = &sample.value else {
                return Err(IngressError::UnsupportedEnvelope);
            };
            // An existing identical latest-state value need not retain this incoming owner.
            if value.as_ref() != [7_u8; 256] {
                return Err(IngressError::TypeMismatch {
                    point_id: sample.point_id,
                });
            }
            Ok(IngressReceipt {
                accepted_samples: 1,
                changed_samples: 0,
            })
        }
        fn accept_before(
            &self,
            generation: IngressGeneration,
            data: &[NorthwardData],
            deadline: std::time::Instant,
        ) -> Result<TimedIngressReceipt, IngressError> {
            let admitted_at = std::time::Instant::now();
            if admitted_at >= deadline {
                return Err(IngressError::AdmissionExpired);
            }
            Ok(TimedIngressReceipt {
                receipt: self.accept(generation, data)?,
                admitted_no_later_than: admitted_at,
            })
        }
        fn accept_with_work(
            &self,
            generation: ng_gateway_sdk::ingress::IngressGeneration,
            data: &[ng_gateway_sdk::northward::NorthwardData],
            deadline: Option<std::time::Instant>,
            _work: &mut ng_gateway_sdk::ingress::IngressWork,
        ) -> Result<
            ng_gateway_sdk::ingress::TimedIngressReceipt,
            ng_gateway_sdk::ingress::IngressError,
        > {
            // This observation double has no authoritative Core preparation workspace.
            match deadline {
                Some(deadline) => self.accept_before(generation, data, deadline),
                None => self.accept(generation, data).map(|receipt| {
                    ng_gateway_sdk::ingress::TimedIngressReceipt {
                        receipt,
                        admitted_no_later_than: std::time::Instant::now(),
                    }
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

    #[test]
    fn alias_sample_capacity_stays_within_fragment_byte_admission() -> Result<(), Box<dyn Error>> {
        let aliases = 9;
        let sample_bytes = std::mem::size_of::<PointSample>();
        let reserved = usize::try_from(aliases)? * (sample_bytes + 128);
        let mut fixture = Fixture::new(
            Dnp3PointGroup::BinaryInput,
            DataType::Boolean,
            aliases,
            1,
            reserved,
            reserved,
        )?;
        let _ = fixture
            .handler
            .begin_fragment(ReadType::SinglePoll, crate::report_tests::response_header());
        fixture.handler.buffer(
            Observation {
                group: Dnp3PointGroup::BinaryInput,
                index: 0,
                flags: None,
                time: None,
            },
            Value::Binary(true),
        );
        let fragment = fixture
            .handler
            .fragment
            .as_ref()
            .ok_or("fixture fragment admission denied")?;
        let retained_sample_bytes = fragment
            .batch
            .iter()
            .map(|envelope| match envelope {
                NorthwardData::Telemetry(data) => data.values.capacity() * sample_bytes,
                NorthwardData::Attributes(data) => data.client_attributes.capacity() * sample_bytes,
                _ => 0,
            })
            .sum::<usize>();
        assert!(
            !fragment.failure,
            "the complete known alias fan-out fits this byte allowance"
        );
        assert!(
            retained_sample_bytes <= fixture.staging.used_bytes(),
            "sample buffers alone retain {retained_sample_bytes} bytes with only {} admitted; PointSample={sample_bytes}, aliases={aliases}, rejected={}",
            fixture.staging.used_bytes(),
            fragment.failure
        );
        Ok(())
    }

    #[tokio::test]
    async fn alias_growth_is_atomic_at_byte_limit_and_accepts_with_sufficient_capacity(
    ) -> Result<(), Box<dyn Error>> {
        let aliases = 9;
        let small = usize::try_from(aliases)? * std::mem::size_of::<PointSample>();
        for reserved in [small, 8192] {
            let mut fixture = Fixture::new(
                Dnp3PointGroup::BinaryInput,
                DataType::Boolean,
                aliases,
                1,
                reserved,
                8192,
            )?;
            let header = crate::report_tests::response_header();
            fixture
                .handler
                .begin_fragment(ReadType::SinglePoll, header)
                .get()
                .await;
            fixture.handler.buffer(
                Observation {
                    group: Dnp3PointGroup::BinaryInput,
                    index: 0,
                    flags: None,
                    time: None,
                },
                Value::Binary(true),
            );
            let fragment = fixture.handler.fragment.as_ref().ok_or("fragment denied")?;
            let samples = fragment
                .batch
                .iter()
                .map(|envelope| match envelope {
                    NorthwardData::Telemetry(data) => data.values.len(),
                    _ => 0,
                })
                .sum::<usize>();
            assert!(fragment.memory.bytes <= fixture.staging.used_bytes());
            let rejected = fragment.failure;
            let result = fixture
                .handler
                .end_fragment(ReadType::SinglePoll, header, None)
                .get()
                .await;
            if reserved == small {
                assert!(
                    rejected,
                    "old/new growth storage must both fit before allocation"
                );
                assert!(samples < usize::try_from(aliases)?);
                assert!(matches!(
                    result,
                    Err(dnp3::master::TaskError::ReadAdmissionRejected)
                ));
                assert!(fixture.samples()?.is_empty());
            } else {
                assert!(!rejected);
                assert_eq!(samples, usize::try_from(aliases)?);
                result?;
                assert_eq!(fixture.samples()?.len(), usize::try_from(aliases)?);
            }
            assert_eq!(
                fixture.staging.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }

    #[test]
    fn aborted_fragment_drops_payload_before_returning_shared_byte_credit(
    ) -> Result<(), Box<dyn Error>> {
        let reserved = 4096;
        let mut fixture = Fixture::new(
            Dnp3PointGroup::OctetString,
            DataType::Binary,
            1,
            8,
            reserved,
            8192,
        )?;
        let budget = fixture.staging.clone();
        let observed = Arc::new(AtomicUsize::new(usize::MAX));
        let _ = fixture
            .handler
            .begin_fragment(ReadType::SinglePoll, crate::report_tests::response_header());
        assert_eq!(
            budget.used_bytes(),
            reserved + ByteBudget::control_bytes().expect("root layout")
        );
        let payload = Bytes::from_owner(ObservedBytes {
            value: vec![7_u8; 256].into_boxed_slice(),
            budget: budget.clone(),
            observed_charge: Arc::clone(&observed),
        });
        let canonical = payload.as_ref().into();
        drop(payload);
        let fragment = fixture
            .handler
            .fragment
            .as_mut()
            .ok_or("fixture fragment admission denied")?;
        fragment
            .batch
            .push(NorthwardData::Telemetry(TelemetryData::new_with_ts(
                1,
                "native outstation",
                Utc::now(),
                vec![PointSample::observed(
                    1,
                    Arc::from("p1"),
                    NGValue::Binary(canonical),
                    Utc::now(),
                )],
            )));

        // Cancellation can retire a native owner after begin_fragment, before end_fragment.
        drop(fixture.handler);
        assert_eq!(
            observed.load(Ordering::SeqCst),
            reserved + ByteBudget::control_bytes().expect("root layout"),
            "the actual payload owner must be destroyed while its byte admission is still held"
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[tokio::test]
    async fn accepted_fragment_drops_local_payload_before_returning_shared_byte_credit(
    ) -> Result<(), Box<dyn Error>> {
        let reserved = 4096;
        let mut fixture = Fixture::new(
            Dnp3PointGroup::OctetString,
            DataType::Binary,
            1,
            8,
            reserved,
            8192,
        )?;
        fixture.handler.ingress = Arc::new(DeduplicatingIngress);
        let observed = Arc::new(AtomicUsize::new(usize::MAX));
        let budget = fixture.staging.clone();
        let header = crate::report_tests::response_header();
        fixture
            .handler
            .begin_fragment(ReadType::SinglePoll, header)
            .get()
            .await;
        let payload = Bytes::from_owner(ObservedBytes {
            value: vec![7_u8; 256].into_boxed_slice(),
            budget: budget.clone(),
            observed_charge: Arc::clone(&observed),
        });
        let canonical = payload.as_ref().into();
        drop(payload);
        let fragment = fixture
            .handler
            .fragment
            .as_mut()
            .ok_or("fixture fragment admission denied")?;
        fragment
            .batch
            .push(NorthwardData::Telemetry(TelemetryData::new_with_ts(
                1,
                "native outstation",
                Utc::now(),
                vec![PointSample::observed(
                    1,
                    Arc::from("p1"),
                    NGValue::Binary(canonical),
                    Utc::now(),
                )],
            )));
        fixture
            .handler
            .end_fragment(ReadType::SinglePoll, header, None)
            .get()
            .await?;
        assert_eq!(observed.load(Ordering::SeqCst),reserved + ByteBudget::control_bytes().expect("root layout"),
            "host acceptance must not return byte credit before the caller's temporary payload is destroyed");
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn parsed_flags_and_unsynchronized_time_survive_sample_mapping() {
        let observation = Observation {
            group: Dnp3PointGroup::AnalogInput,
            index: 1,
            flags: Some(Flags::new(Flags::ONLINE.value | Flags::REFERENCE_ERR.value)),
            time: Some(Time::unsynchronized(1234)),
        };
        let mut sample =
            PointSample::observed(1, Arc::from("value"), NGValue::Float64(1.0), Utc::now());
        observation.apply(&mut sample);
        assert_eq!(
            sample.source_quality.validity,
            QualityValidity::Questionable
        );
        assert_eq!(
            sample
                .source_quality
                .raw
                .as_ref()
                .map(|raw| raw.bytes.as_ref()),
            Some(&[0x41][..])
        );
        assert_eq!(
            sample
                .time_quality
                .as_ref()
                .and_then(|quality| quality.clock_not_synchronized),
            Some(true)
        );
        assert_eq!(
            sample.source_time.map(|time| time.timestamp_millis()),
            Some(1234)
        );
    }

    #[test]
    fn flags_absent_on_wire_are_not_fabricated() {
        let observation = Observation {
            group: Dnp3PointGroup::BinaryInput,
            index: 1,
            flags: None,
            time: None,
        };
        let mut sample =
            PointSample::observed(1, Arc::from("value"), NGValue::Boolean(true), Utc::now());
        observation.apply(&mut sample);
        assert_eq!(sample.source_quality.validity, QualityValidity::Unknown);
        assert!(sample.source_quality.raw.is_none());
    }
}
