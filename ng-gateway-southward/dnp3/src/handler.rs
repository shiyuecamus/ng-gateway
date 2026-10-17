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
use ng_gateway_sdk::sample::time::SourceTimeStatus;
use ng_gateway_sdk::{
    ingress::{IngressGeneration, PendingIngressBudget, PendingIngressLease, SampleIngress},
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    sample::{PointSample, QualityValidity, RawQuality, SourceQuality, TimeQuality},
    southward::types::DataPointType,
};
use std::{collections::HashMap, sync::Arc};

/// Parsed source evidence for one DNP3 measurement, with absent flags explicit.
struct Observation {
    group: Dnp3PointGroup,
    index: u16,
    flags: Option<Flags>,
    time: Option<Time>,
}

impl Observation {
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
                protocol: Arc::from(format!("dnp3/{:?}/flags", self.group)),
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
    staging: Arc<PendingIngressBudget>,
    generation: IngressGeneration,
    object_limit: usize,
    byte_limit: usize,
    received: Option<DateTime<Utc>>,
    objects: usize,
    bytes: usize,
    failure: bool,
    lease: Option<PendingIngressLease>,
    positions: HashMap<i32, usize>,
    telemetry_buffer: HashMap<i32, (Arc<str>, Vec<PointSample>)>,
    attribute_buffer: HashMap<i32, (Arc<str>, Vec<PointSample>)>,
}
impl Dnp3SoeHandler {
    /// Bind the host staging owner, original generation and exact local fragment limits.
    pub fn new(
        points: Arc<Points>,
        ingress: Arc<dyn SampleIngress>,
        generation: IngressGeneration,
        staging: Arc<PendingIngressBudget>,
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
            received: None,
            objects: 0,
            bytes: 0,
            failure: false,
            lease: None,
            positions: HashMap::new(),
            telemetry_buffer: HashMap::new(),
            attribute_buffer: HashMap::new(),
        }
    }
    fn buffer(&mut self, observation: Observation, value: Value<'_>) {
        let Some(received) = self.received else {
            self.failure = true;
            return;
        };
        if self.failure {
            return;
        }
        self.objects += 1;
        if self.objects > self.object_limit {
            self.failure = true;
            return;
        }
        for meta in self
            .points
            .projections(observation.group, observation.index)
        {
            let reservation = value.maximum_output_bytes(meta);
            let Some(bytes) = self
                .bytes
                .checked_add(reservation)
                .filter(|bytes| *bytes <= self.byte_limit)
            else {
                self.failure = true;
                break;
            };
            let value = match value.project(meta) {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!(point_id=meta.point_id, %error, "DNP3 complete fragment projection failed");
                    self.failure = true;
                    break;
                }
            };
            self.bytes = bytes;
            let mut sample =
                PointSample::observed(meta.point_id, Arc::clone(&meta.key), value, received);
            observation.apply(&mut sample);
            let target = match meta.kind {
                DataPointType::Telemetry => &mut self.telemetry_buffer,
                DataPointType::Attribute => &mut self.attribute_buffer,
            };
            let entry = target
                .entry(meta.device_id)
                .or_insert_with(|| (Arc::clone(&meta.device_name), Vec::new()));
            if let Some(&position) = self.positions.get(&meta.point_id) {
                entry.1[position] = sample;
            } else {
                self.positions.insert(meta.point_id, entry.1.len());
                entry.1.push(sample);
            }
        }
    }
}

impl ReadHandler for Dnp3SoeHandler {
    fn begin_fragment(&mut self, _: ReadType, _: ResponseHeader) -> MaybeAsync<()> {
        self.received = Some(Utc::now());
        self.objects = 0;
        self.bytes = 0;
        self.lease = self.staging.reserve(self.byte_limit);
        self.failure = self.lease.is_none();
        self.positions.clear();
        self.telemetry_buffer.clear();
        self.attribute_buffer.clear();
        MaybeAsync::ready(())
    }

    fn end_fragment(
        &mut self,
        _: ReadType,
        _: ResponseHeader,
        context: Option<&dnp3::master::ReadContext>,
    ) -> MaybeAsync<Result<(), TaskError>> {
        let fragment_lease = self.lease.take();
        if let Some(error) = context.and_then(|context| context.check().err()) {
            self.telemetry_buffer.clear();
            self.attribute_buffer.clear();
            self.received = None;
            return MaybeAsync::ready(Err(error));
        }
        if self.failure {
            self.telemetry_buffer.clear();
            self.attribute_buffer.clear();
            return MaybeAsync::ready(Err(TaskError::ReadAdmissionRejected));
        }
        let Some(now) = self.received.take() else {
            return MaybeAsync::ready(Err(TaskError::ReadAdmissionRejected));
        };
        let mut batch = Vec::new();
        for (device_id, (device_name, values)) in self.telemetry_buffer.drain() {
            if !values.is_empty() {
                batch.push(NorthwardData::Telemetry(TelemetryData::new_with_ts(
                    device_id,
                    device_name.as_ref(),
                    now,
                    values,
                )));
            }
        }
        for (device_id, (device_name, values)) in self.attribute_buffer.drain() {
            if !values.is_empty() {
                batch.push(NorthwardData::Attributes(
                    AttributeData::new_client_attributes_with_ts(
                        device_id,
                        device_name.as_ref(),
                        now,
                        values,
                    ),
                ));
            }
        }
        if !batch.is_empty() {
            let accepted = match context {
                Some(context) => self
                    .ingress
                    .accept_before(self.generation, &batch, context.deadline())
                    .map(|timed| timed.receipt),
                None => self.ingress.accept(self.generation, &batch),
            };
            if let Err(error) = accepted {
                tracing::warn!(envelopes = batch.len(), %error, "DNP3 latest-state fragment admission rejected");
                return MaybeAsync::ready(Err(TaskError::ReadAdmissionRejected));
            }
        }
        drop(fragment_lease);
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
    use super::Observation;
    use crate::types::Dnp3PointGroup;
    use chrono::Utc;
    use dnp3::app::measurement::{Flags, Time};
    use ng_gateway_sdk::{
        sample::{PointSample, QualityValidity},
        value::NGValue,
    };
    use std::sync::Arc;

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
