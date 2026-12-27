//! Complete source projection with precompiled numeric cursors and bounded outputs.

use super::receiver::{Field, Limits, PointBinding};
use crate::{
    config::{config_error, PathStep},
    mapping::{at, scalar, source_quality, source_time, ScalarCodec},
    model::Device,
    observation::Signal,
};
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    sample::{
        time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
        Freshness, PointSample, SampleOrigin, SampleUpdateKind,
    },
    value::data_type::DataType,
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    error::{DriverError, DriverResult},
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    southward::{
        codec::ValueCodec,
        commissioning::observation::Tap,
        types::{AccessMode, DataPointType, Status},
        RuntimeDevice, RuntimePoint,
    },
};

use ng_proto_iec61850::mms::{
    data::Data,
    model::{Shape, Step},
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    iter,
    mem::size_of,
    sync::Arc,
};

/// Member position and numeric cursor are fixed before capture input can be read.
struct Cursor {
    member: usize,
    path: Box<[usize]>,
}

impl Cursor {
    /// Compile the semantic selector against one complete member type.
    fn compile<'a>(field: &Field, members: &'a [Shape]) -> DriverResult<(Self, &'a Shape)> {
        let shape = members
            .get(field.member_index)
            .ok_or_else(|| config_error("GOOSE field member is outside the complete data set"))?;
        let (path, selected) = shape
            .path(field.path.iter().map(Step::from))
            .map_err(|cause| config_error(cause.to_string()))?;
        Ok((
            Self {
                member: field.member_index,
                path: path.into_boxed_slice(),
            },
            selected,
        ))
    }

    /// Select the already type-checked member without names, scans or allocations.
    fn value<'a, 'wire>(&self, values: &'a [Data<'wire>]) -> DriverResult<&'a Data<'wire>> {
        at(
            values
                .get(self.member)
                .ok_or_else(|| config_error("GOOSE field member disappeared"))?,
            &self.path,
        )
    }
}

/// One point's independent value, quality and source-time membership.
struct CompiledPoint {
    point: Arc<dyn RuntimePoint>,
    key: Arc<str>,
    value: Cursor,
    quality: Option<Cursor>,
    time: Option<Cursor>,
}

/// Fixed device/kind output grouping; no hash map is built on receive.
struct Group {
    device: Arc<dyn RuntimeDevice>,
    kind: DataPointType,
    points: Vec<CompiledPoint>,
}

/// One complete immutable field plan; duplicate member positions remain legal.
pub(super) struct Projection {
    groups: Vec<Group>,
    pub(super) count: usize,
    base_bytes: usize,
    max_output_bytes: usize,
}

/// Destroy all candidate samples before releasing their host-shared staging charge.
pub(super) struct Samples {
    pub(super) data: Vec<NorthwardData>,
    received: DateTime<Utc>,
    _lease: ByteLease,
}

impl Projection {
    /// Projection order and the original group order are identical, including duplicate slots.
    pub(super) fn observe(&self, tap: &Tap<Signal>, samples: &Samples) {
        if self.groups.len() != samples.data.len() {
            tap.mark_gap();
            return;
        }
        for (group, data) in self.groups.iter().zip(&samples.data) {
            let Some(device) = group.device.downcast_ref::<Device>() else {
                tap.mark_gap();
                continue;
            };
            let values = match data {
                NorthwardData::Telemetry(data) => &data.values,
                NorthwardData::Attributes(data) => &data.client_attributes,
                _ => {
                    tap.mark_gap();
                    continue;
                }
            };
            if values.len() != group.points.len() {
                tap.mark_gap();
                continue;
            }
            Signal::goose(
                tap,
                &device.logical_device,
                group
                    .points
                    .iter()
                    .map(|binding| &binding.point)
                    .zip(values),
            );
        }
    }

    /// Validate point ownership and every semantic field before compiling receive cursors.
    pub(super) fn compile(
        channel: i32,
        members: &[Shape],
        mut bindings: Vec<PointBinding>,
        limits: Limits,
    ) -> DriverResult<Self> {
        if channel <= 0
            || bindings.is_empty()
            || bindings.len() > limits.max_points
            || limits.max_points > 65_536
            || limits.max_devices == 0
            || limits.max_output_bytes == 0
            || limits.max_model_bytes == 0
        {
            return Err(config_error(
                "GOOSE projection requires bounded complete point and byte policies",
            ));
        }
        let count = bindings.len();
        bindings.sort_by_key(|binding| {
            (
                binding.device.id(),
                match binding.point.r#type() {
                    DataPointType::Telemetry => 0,
                    DataPointType::Attribute => 1,
                },
                binding.point.id(),
            )
        });
        // Admit index/group/cursor work before allocating construction metadata.
        let group_count = 1 + bindings
            .windows(2)
            .filter(|pair| {
                pair[0].device.id() != pair[1].device.id()
                    || pair[0].point.r#type() != pair[1].point.r#type()
            })
            .count();
        let mut admitted_model =
            size_of::<Self>() + group_count * (size_of::<Group>() + size_of::<usize>());
        for binding in &bindings {
            let mut bytes = 2 * size_of::<CompiledPoint>()
                + binding.point.key().len()
                + binding.device.device_name().len()
                + 128;
            for field in iter::once(&binding.value)
                .chain(binding.quality.iter())
                .chain(binding.time.iter())
            {
                if field.path.len() > 64 || field.path.iter().any(|step| matches!(step, PathStep::Component(name) if name.is_empty() || name.len() > 255)) { return Err(config_error("GOOSE field path exceeds its name/depth policy")); }
                bytes = bytes
                    .checked_add(field.path.len() * size_of::<usize>())
                    .ok_or_else(|| resource("GOOSE model byte overflow"))?;
            }
            admitted_model = admitted_model
                .checked_add(bytes)
                .filter(|bytes| *bytes <= limits.max_model_bytes)
                .ok_or_else(|| resource("GOOSE projection model bytes"))?;
        }
        let mut points = BTreeSet::new();
        let mut devices: BTreeMap<i32, Arc<dyn RuntimeDevice>> = BTreeMap::new();
        let mut keys = BTreeSet::new();
        let mut group_sizes: Vec<usize> = Vec::new();
        group_sizes
            .try_reserve_exact(group_count)
            .map_err(|_| resource("GOOSE group count allocation"))?;
        let mut last_group = None;
        for binding in &bindings {
            let group = (binding.device.id(), binding.point.r#type());
            if last_group == Some(group) {
                let size = group_sizes
                    .last_mut()
                    .ok_or_else(|| config_error("GOOSE group count disappeared"))?;
                *size += 1;
            } else {
                group_sizes
                    .try_reserve(1)
                    .map_err(|_| resource("GOOSE group count allocation"))?;
                group_sizes.push(1);
                last_group = Some(group);
            }
        }
        let mut groups: Vec<Group> = Vec::new();
        groups
            .try_reserve_exact(group_sizes.len())
            .map_err(|_| resource("GOOSE group allocation"))?;
        let mut model_bytes = size_of::<Self>() + groups.capacity() * size_of::<Group>();
        let mut base_bytes = 0usize;
        for binding in bindings {
            let point = &binding.point;
            if point.id() <= 0
                || binding.device.id() <= 0
                || point.device_id() != binding.device.id()
                || binding.device.channel_id() != channel
                || binding.device.status() != Status::Enabled
                || point.access_mode() != AccessMode::Read
                || point.key().is_empty()
                || point.key().len() > 128
                || binding.device.device_name().len() > 256
                || !points.insert(point.id())
                || !keys.insert((point.device_id(), point.key().to_string()))
            {
                return Err(config_error(
                    "GOOSE points must have unique, enabled, channel-owned read identities",
                ));
            }
            if let Some(registered) = devices.get(&binding.device.id()) {
                if !Arc::ptr_eq(registered, &binding.device) {
                    return Err(config_error(
                        "GOOSE device identity resolves to different runtime owners",
                    ));
                }
            } else {
                devices.insert(binding.device.id(), Arc::clone(&binding.device));
            }
            if devices.len() > limits.max_devices {
                return Err(config_error("GOOSE projection device count exceeds policy"));
            }
            if matches!(
                point.data_type(),
                DataType::Int64 | DataType::UInt64 | DataType::Int128
            ) && (!point.transform().is_identity_numeric()
                || point.min_value().is_some()
                || point.max_value().is_some())
            {
                return Err(config_error(
                    "GOOSE wide integers require exact identity transforms and no floating bounds",
                ));
            }
            let field_depth = binding.value.path.len()
                + binding.quality.as_ref().map_or(0, |field| field.path.len())
                + binding.time.as_ref().map_or(0, |field| field.path.len());
            model_bytes = model_bytes
                .checked_add(
                    size_of::<CompiledPoint>()
                        + point.key().len()
                        + field_depth * size_of::<usize>()
                        + 128,
                )
                .ok_or_else(|| resource("GOOSE model byte overflow"))?;
            if model_bytes > limits.max_model_bytes {
                return Err(resource("GOOSE projection model bytes"));
            }
            let (value, shape) = Cursor::compile(&binding.value, members)?;
            ScalarCodec { shape }.check_type(point.data_type())?;
            let quality = binding
                .quality
                .as_ref()
                .map(|field| {
                    let (cursor, shape) = Cursor::compile(field, members)?;
                    if !matches!(shape, Shape::Bits(size) if matches!(size.unsigned_abs(), 13 | 14))
                    {
                        return Err(config_error(
                            "GOOSE quality selector must name an actual 13/14-bit quality field",
                        ));
                    }
                    Ok(cursor)
                })
                .transpose()?;
            let time = binding
                .time
                .as_ref()
                .map(|field| {
                    let (cursor, shape) = Cursor::compile(field, members)?;
                    if !matches!(shape, Shape::Utc) {
                        return Err(config_error(
                            "GOOSE source time must name an actual member UTC field",
                        ));
                    }
                    Ok(cursor)
                })
                .transpose()?;
            if groups.last().is_none_or(|group| {
                group.device.id() != binding.device.id() || group.kind != point.r#type()
            }) {
                let mut compiled = Vec::new();
                let group_count = group_sizes[groups.len()];
                compiled
                    .try_reserve_exact(group_count)
                    .map_err(|_| resource("GOOSE point cursor allocation"))?;
                model_bytes = model_bytes
                    .checked_add(
                        compiled.capacity() * size_of::<CompiledPoint>()
                            + binding.device.device_name().len(),
                    )
                    .ok_or_else(|| resource("GOOSE model byte overflow"))?;
                if model_bytes > limits.max_model_bytes {
                    return Err(resource("GOOSE projection model bytes"));
                }
                base_bytes = base_bytes
                    .checked_add(size_of::<NorthwardData>() + binding.device.device_name().len())
                    .ok_or_else(|| resource("GOOSE output descriptor overflow"))?;
                groups.push(Group {
                    device: binding.device,
                    kind: point.r#type(),
                    points: compiled,
                });
            } else if !groups
                .last()
                .is_some_and(|group| Arc::ptr_eq(&group.device, &binding.device))
            {
                return Err(config_error(
                    "GOOSE device identity resolves to different runtime owners",
                ));
            }
            base_bytes = base_bytes
                .checked_add(size_of::<PointSample>() + 128)
                .ok_or_else(|| resource("GOOSE sample descriptor overflow"))?;
            let key = Arc::from(point.key());
            groups
                .last_mut()
                .ok_or_else(|| config_error("GOOSE group disappeared"))?
                .points
                .push(CompiledPoint {
                    point: binding.point,
                    key,
                    value,
                    quality,
                    time,
                });
        }
        if base_bytes > limits.max_output_bytes {
            return Err(resource("GOOSE output descriptors"));
        }
        Ok(Self {
            groups,
            count,
            base_bytes,
            max_output_bytes: limits.max_output_bytes,
        })
    }

    /// Admit a complete output before allocating or copying any received variable payload.
    pub(super) fn project(
        &self,
        values: &[Data<'_>],
        event_time: [u8; 8],
        origin: SampleOrigin,
        received: DateTime<Utc>,
        budget: &ByteBudget,
    ) -> DriverResult<Samples> {
        let (event_time, _) = source_time(&Data::UtcTime(event_time))?;
        let mut bytes = self.base_bytes;
        for group in &self.groups {
            for point in &group.points {
                let payload = match point.value.value(values)? {
                    Data::OctetString(value) => value.len(),
                    Data::VisibleString(value) | Data::MmsString(value) => value.len(),
                    Data::BitString(value) => {
                        value
                            .as_bits()
                            .map_err(|cause| config_error(cause.to_string()))?
                            .bytes()
                            .len()
                            + 1
                    }
                    Data::BinaryTime(_) => 6,
                    _ => 0,
                };
                bytes = bytes
                    .checked_add(
                        payload
                            + usize::from(point.quality.is_some()) * 2
                            + usize::from(point.time.is_some()),
                    )
                    .filter(|bytes| *bytes <= self.max_output_bytes)
                    .ok_or_else(|| resource("GOOSE projected sample bytes"))?;
            }
        }
        let lease = budget
            .reserve(bytes)
            .ok_or_else(|| resource("host pending ingress bytes for GOOSE"))?;
        let mut data = Vec::new();
        data.try_reserve_exact(self.groups.len())
            .map_err(|_| resource("GOOSE output group allocation"))?;
        for group in &self.groups {
            let mut samples = Vec::new();
            samples
                .try_reserve_exact(group.points.len())
                .map_err(|_| resource("GOOSE sample allocation"))?;
            for point in &group.points {
                let wire = scalar(point.value.value(values)?, point.point.data_type())?;
                let value = ValueCodec::wire_to_logical_value(
                    &wire,
                    point.point.data_type(),
                    point
                        .point
                        .transform()
                        .resolve_logical_datatype(point.point.data_type()),
                    point.point.transform(),
                )?;
                let mut sample = PointSample::observed(
                    point.point.id(),
                    Arc::clone(&point.key),
                    value,
                    received,
                );
                sample.origin = origin.clone();
                sample.protocol_time = Some(ProtocolTimestamp {
                    kind: ProtocolTimeKind::DatasetStateChanged,
                    time: event_time,
                });
                sample.source_time_status = SourceTimeStatus::NotBound;
                if let Some(cursor) = &point.quality {
                    sample.source_quality = source_quality(cursor.value(values)?)?;
                }
                if let Some(cursor) = &point.time {
                    let (time, quality) = source_time(cursor.value(values)?)?;
                    sample.source_time = Some(time);
                    sample.source_time_status = SourceTimeStatus::Provided;
                    sample.time_quality = Some(quality);
                }
                samples.push(sample);
            }
            data.push(match group.kind {
                DataPointType::Telemetry => NorthwardData::Telemetry(TelemetryData {
                    device_id: group.device.id(),
                    device_name: group.device.device_name().into(),
                    timestamp: received,
                    values: samples,
                    metadata: HashMap::new(),
                }),
                DataPointType::Attribute => NorthwardData::Attributes(AttributeData {
                    device_id: group.device.id(),
                    device_name: group.device.device_name().into(),
                    timestamp: received,
                    client_attributes: samples,
                    shared_attributes: Vec::new(),
                    server_attributes: Vec::new(),
                }),
            });
        }
        Ok(Samples {
            data,
            received,
            _lease: lease,
        })
    }
}

impl Samples {
    /// Renew a verified unchanged state in place; a refused admission restores this time.
    /// Values, raw quality, source timestamps and origin are never reconstructed.
    pub(super) fn renew(&mut self, received: DateTime<Utc>) -> DateTime<Utc> {
        let previous = self.received;
        for data in &mut self.data {
            let samples = match data {
                NorthwardData::Telemetry(data) => {
                    data.timestamp = received;
                    &mut data.values
                }
                NorthwardData::Attributes(data) => {
                    data.timestamp = received;
                    &mut data.client_attributes
                }
                _ => continue,
            };
            for sample in samples {
                sample.received_time = Some(received);
                sample.state_changed_at = received;
                sample.update_kind = SampleUpdateKind::Observation;
            }
        }
        self.received = received;
        previous
    }

    /// Apply only gateway freshness, preserving every value, raw quality and source clock.
    pub(super) fn freshness(&mut self, freshness: Freshness, changed: DateTime<Utc>) -> bool {
        let mut updated = false;
        for data in &mut self.data {
            let samples = match data {
                NorthwardData::Telemetry(data) => &mut data.values,
                NorthwardData::Attributes(data) => &mut data.client_attributes,
                _ => continue,
            };
            for sample in samples {
                if sample.freshness != freshness {
                    sample.freshness = freshness;
                    sample.state_changed_at = changed;
                    sample.update_kind = SampleUpdateKind::Freshness;
                    updated = true;
                }
            }
        }
        updated
    }
}

/// One explicit resource refusal; it never becomes a successful partial projection.
fn resource(name: &str) -> DriverError {
    DriverError::ResourceExhausted {
        resource: name.into(),
    }
}
